use super::super::super::{Control, GitShared, PageKey, RuntimeMode, Summary, Tool};
use super::*;
use jchtools_file_core::control::ArchiveCount;
use std::sync::{atomic::Ordering::Relaxed, Arc};

#[test]
fn batch_flush_keeps_last_status_and_does_not_starve_following_events() {
    let (pump, ui) = fixture();
    for index in 0..256 {
        send(&pump, Event::Status(format!("进度 {index}")));
    }
    send(&pump, Event::Log("后一批日志".into()));
    assert!(!pump.drain(&ui));
    assert_eq!(ui.get_status(), "进度 255");
    assert_eq!(effects(&ui), [Effect::Wake]);
    assert!(pump.state.borrow().logs.is_empty());

    ui.set_paused(true);
    send(&pump, Event::Status("暂停中的迟到结果".into()));
    send(&pump, Event::Notice("取消已申请".into()));
    pump.drain(&ui);
    assert_eq!(ui.get_status(), "进度 255");
    assert_eq!(ui.get_notice_text(), "取消已申请");
    assert_eq!(pump.state.borrow().logs[0], "后一批日志");
}

#[test]
fn organizer_terminal_disables_stale_plan_before_new_page_arrives() {
    let (pump, ui) = fixture();
    *ui.directory.borrow_mut() = "资料".into();
    ui.set_busy(true);
    ui.set_paused(true);
    ui.set_ready(true);
    ui.set_plan_editable(true);
    ui.set_plan_next_enabled(true);
    {
        let mut state = pump.state.borrow_mut();
        state.task = Some("旧任务".into());
        state.page = 2;
        state.page_starts = vec![0, 100, 200];
        state.plan_filter = Some("move".into());
        state.applying = true;
        state.control = Some(Arc::new(Control::default()));
    }
    let summary = Summary {
        scanned: 23,
        planned_delete: 4,
        planned_move: 3,
        planned_git: 1,
        planned_empty: 2,
        ..Summary::default()
    };
    send(&pump, Event::Status("扫描中".into()));
    assert!(dispatch(&pump, &ui, Event::Ready("新任务".into(), summary)));
    assert!(ui.get_status().contains("分析完成（只读）"));
    assert_eq!(*ui.panel.borrow(), 1);
    assert!(ui.get_has_task());
    assert!(
        !ui.get_busy() && !ui.get_paused() && !*ui.ready.borrow() && !*ui.plan_editable.borrow()
    );
    assert!(!*ui.plan_next_enabled.borrow());
    assert_eq!(*ui.plan_git_count.borrow(), 1);
    assert_eq!(pump.state.borrow().planned, 9);
    assert_eq!(
        effects(&ui),
        [Effect::LoadPlan {
            path: "新任务".into(),
            directory: "资料".into(),
            page: Some((0, 0, None)),
            summary: false
        }]
    );

    pump.state.borrow_mut().close_after = true;
    let summary = Summary {
        deleted: 2,
        errors: 1,
        planned_delete: u64::MAX,
        ..Summary::default()
    };
    assert!(dispatch(
        &pump,
        &ui,
        Event::Done("执行任务".into(), summary)
    ));
    assert!(ui
        .get_status()
        .contains("永久删除 2 项（不可恢复）· 错误 1 项"));
    assert_eq!(*ui.plan_delete_count.borrow(), i32::MAX);
    assert!(effects(&ui).contains(&Effect::Quit));
    assert!(!pump.state.borrow().close_after);
}

#[cfg(windows)]
#[test]
fn confirmed_close_waits_for_visual_transfer_and_other_tasks_in_both_orders() {
    use super::super::super::visual_transfer;

    for visual_finishes_first in [true, false] {
        let (pump, ui) = fixture();
        pump.state.borrow_mut().close_after = true;
        *ui.visual_transfer_active.borrow_mut() = true;
        ui.set_busy(true);
        let finish_visual_transfer = || {
            *ui.visual_transfer_active.borrow_mut() = false;
            visual_transfer::close_after_transfer(&ui, &pump.state);
        };
        let finish_other = || dispatch(&pump, &ui, Event::Done("执行任务".into(), Summary::default()));

        if visual_finishes_first {
            finish_visual_transfer();
        } else {
            finish_other();
        }
        assert!(pump.state.borrow().close_after);
        assert!(!effects(&ui).contains(&Effect::Quit));

        if visual_finishes_first {
            finish_other();
        } else {
            finish_visual_transfer();
        }
        assert!(!pump.state.borrow().close_after);
        assert_eq!(effects(&ui).iter().filter(|effect| **effect == Effect::Quit).count(), 1);
    }
}

#[test]
fn failed_cancelled_and_read_only_outcomes_never_claim_files_were_restored() {
    let (pump, ui) = fixture();
    ui.set_busy(true);
    assert!(dispatch(&pump, &ui, Event::Failed("扫描失败".into())));
    assert!(ui.get_status().contains("未修改任何文件"));
    assert_eq!(ui.error_text.borrow().as_str(), "扫描失败");

    let control = Arc::new(Control::default());
    control.cancel();
    {
        let mut state = pump.state.borrow_mut();
        state.control = Some(control);
        state.extract_task = Some("解压任务".into());
        state.fail_page = 2;
        state.applying = true;
        state.task = Some("整理任务".into());
        state.page = 1;
        state.page_starts = vec![0, 91];
        state.plan_filter = Some("delete".into());
        state.close_after = true;
    }
    ui.set_error_text("".into());
    assert!(dispatch(
        &pump,
        &ui,
        Event::Cancelled("已应用户要求停止".into())
    ));
    assert!(ui.get_status().contains("不会自动回滚"));
    assert_eq!(ui.get_notice_text(), "已应用户要求停止");
    assert!(ui.error_text.borrow().is_empty());
    assert_eq!(
        effects(&ui),
        [
            Effect::LoadPlan {
                path: "整理任务".into(),
                directory: String::new(),
                page: Some((91, 1, Some("delete".into()))),
                summary: true
            },
            Effect::Quit
        ]
    );
    assert_eq!(pump.state.borrow().logs.back().unwrap(), "已应用户要求停止");

    let shared = Arc::new(GitShared::new());
    *shared.state.lock().unwrap() = "失败".into();
    *shared.stage.lock().unwrap() = "预检".into();
    {
        let mut state = pump.state.borrow_mut();
        state.runtime = RuntimeMode::Git;
        state.git_shared = Some(shared);
    }
    dispatch(&pump, &ui, Event::Failed("无法读取配置".into()));
    assert!(!ui.get_status().contains("未修改任何文件"));
    assert_eq!(ui.git_state.borrow().as_str(), "失败");
    assert_eq!(ui.git_stage.borrow().as_str(), "预检");
    assert!(pump.state.borrow().git_shared.is_none());
}

#[test]
fn late_cancel_request_does_not_turn_an_actual_failure_into_cancellation() {
    let (pump, ui) = fixture();
    ui.set_busy(true);
    let control = Arc::new(Control::default());
    control.cancel();
    pump.state.borrow_mut().control = Some(control);
    dispatch(&pump, &ui, Event::Failed("权限不足".into()));
    assert_eq!(ui.get_error_text(), "权限不足");
    assert!(ui.get_notice_text().is_empty());
}

#[test]
fn extract_count_replies_cannot_unlock_a_stale_or_empty_confirmation() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::Extract);
    *ui.directory.borrow_mut() = "归档".into();
    ui.set_confirm_kind(1);
    ui.set_confirm_pending(true);
    ui.set_confirm_text("清点中".into());
    pump.state.borrow_mut().extract_generation = 7;
    dispatch(
        &pump,
        &ui,
        Event::ExtractCount(6, Ok(ArchiveCount { archives: 99, ..ArchiveCount::default() })),
    );
    assert_eq!(ui.confirm_text.borrow().as_str(), "清点中");
    let skipped = ArchiveCount {
        archives: 0,
        git_directories: 1,
        quarantine_directories: 2,
        excluded_directories: 3,
        excluded_files: 4,
        link_entries: 5,
        protected_system_directories: 6,
        ..ArchiveCount::default()
    };
    for archives in [0, 2] {
        dispatch(
            &pump,
            &ui,
            Event::ExtractCount(7, Ok(ArchiveCount { archives, ..skipped })),
        );
        let text = ui.confirm_text.borrow();
        assert!(text.contains("Git 目录 1 个"));
        assert!(text.contains("隔离目录 2 个"));
        assert!(text.contains("用户排除：目录 3 个、文件 4 个"));
        if archives == 0 {
            assert!(*ui.confirm_pending.borrow());
            assert!(text.contains("不启动空解压任务"));
        } else {
            assert!(!*ui.confirm_pending.borrow());
            assert!(text.contains("清点到 2 个压缩包"));
            assert!(text.contains("归档"));
        }
    }
    dispatch(&pump, &ui, Event::ExtractCount(7, Err("目录失效".into())));
    assert_eq!(ui.get_confirm_kind(), 0);
    assert_eq!(ui.error_text.borrow().as_str(), "目录失效");
    dispatch(
        &pump,
        &ui,
        Event::ExtractCount(7, Ok(ArchiveCount { archives: 1, ..ArchiveCount::default() })),
    );
    assert_eq!(ui.get_confirm_kind(), 0);
}

#[test]
fn extract_terminal_preserves_plan_flags_and_current_failure_page() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::Extract);
    ui.set_panel(2);
    ui.set_has_task(true);
    ui.set_ready(true);
    ui.set_busy(true);
    let summary = Summary {
        archives_ok: 4,
        deleted: 8,
        ..Summary::default()
    };
    assert!(dispatch(
        &pump,
        &ui,
        Event::ExtractDone("解压任务".into(), summary)
    ));
    assert!(ui.get_has_task() && *ui.ready.borrow() && !ui.get_busy());
    assert!(ui.get_status().contains("成功 4 包"));
    assert!(ui.metrics.borrow().contains("永久删除 8 个"));
    assert_eq!(effects(&ui), [Effect::FailPage(0)]);
    pump.state.borrow_mut().fail_page = 3;
    pump.state.borrow_mut().fail_requested_page = 3;
    pump.state.borrow_mut().close_after = true;
    let summary = Summary {
        archives_ok: 1,
        archives_failed: 3,
        archives_quarantined: 2,
        ..Summary::default()
    };
    dispatch(&pump, &ui, Event::ExtractDone("解压任务".into(), summary));
    assert!(ui.get_status().contains("未完全解开 3 包，已保留"));
    assert_eq!(*ui.quarantined_count.borrow(), 2);
    assert_eq!(effects(&ui), [Effect::FailPage(3), Effect::Quit]);
}

#[test]
fn git_progress_and_early_terminal_keep_diagnostics_and_final_fields() {
    let (pump, ui) = fixture();
    let shared = Arc::new(GitShared::new());
    *shared.branch.lock().unwrap() = "topic".into();
    *shared.upstream.lock().unwrap() = "origin/topic".into();
    *shared.current.lock().unwrap() = "资料.md".into();
    shared.retry.store(2, Relaxed);
    shared.retry_wait.store(7, Relaxed);
    let mut state = pump.state.borrow_mut();
    state.runtime = RuntimeMode::Git;
    state.tool = Tool::Git;
    ui.set_active_page(PageKey::Git);
    state.control = Some(Arc::new(Control::default()));
    drop(state);
    ui.set_busy(true);
    ui.set_metrics("未收到进度".into());
    pump.refresh_runtime(&ui);
    assert_eq!(ui.metrics.borrow().as_str(), "未收到进度");

    pump.state.borrow_mut().git_shared = Some(shared.clone());
    pump.refresh_runtime(&ui);
    assert_eq!(*ui.progress.borrow(), -1.0);
    shared.total.store(2, Relaxed);
    shared.done.store(1, Relaxed);
    pump.refresh_runtime(&ui);
    assert_eq!(*ui.progress.borrow(), 0.5);
    assert_eq!(*ui.git_retry_wait.borrow(), 7);
    assert_eq!(ui.progress_note.borrow().as_str(), "1 / 2");

    shared.done.store(2, Relaxed);
    *shared.stage.lock().unwrap() = "结束".into();
    *shared.state.lock().unwrap() = "成功".into();
    pump.state.borrow_mut().close_after = true;
    assert!(dispatch(&pump, &ui, Event::GitDone("已推送 topic".into())));
    assert_eq!(ui.git_stage.borrow().as_str(), "结束");
    assert_eq!(ui.git_branch.borrow().as_str(), "topic");
    assert_eq!(ui.git_upstream.borrow().as_str(), "origin/topic");
    assert_eq!(ui.git_current.borrow().as_str(), "资料.md");
    assert_eq!(*ui.git_done.borrow(), 2);
    assert_eq!(*ui.git_total.borrow(), 2);
    assert_eq!(ui.get_status(), "已推送 topic");
    assert_eq!(effects(&ui), [Effect::Quit]);

    let failure = "无法开始：检查 Git 仓库目录「C:/repo」（git rev-parse --show-toplevel）失败（退出码 128）：fatal: bad config line 1 in file C:/not a git repository/.gitconfig";
    dispatch(&pump, &ui, Event::GitDone(failure.into()));
    assert_eq!(ui.get_status(), failure);
    assert_eq!(pump.state.borrow().logs.back().unwrap(), failure);
}

#[test]
fn md_conflict_ignores_late_results_and_terminal_preserves_actual_counts_and_errors() {
    let (pump, ui) = fixture();
    let begin = |control| {
        let mut state = pump.state.borrow_mut();
        state.control = Some(control);
        state.runtime = RuntimeMode::Md;
        state.tool = Tool::Md;
        ui.set_active_page(PageKey::Md);
        ui.set_busy(true);
    };
    begin(Arc::new(Control::default()));
    assert!(dispatch(&pump, &ui, Event::MdNeedsConfirm("覆盖分片".into())));
    assert_eq!(ui.get_confirm_kind(), 4);
    assert_eq!(ui.confirm_text.borrow().as_str(), "覆盖分片");

    ui.set_confirm_kind(0);
    let cancelled = Arc::new(Control::default());
    cancelled.cancel();
    begin(cancelled);
    dispatch(&pump, &ui, Event::MdNeedsConfirm("迟到的覆盖冲突".into()));
    assert_eq!(ui.get_confirm_kind(), 0);
    assert!(ui.get_status().contains("已取消"));
    assert!(!ui.get_busy());

    let failed = Arc::new(Control::default());
    failed.set_planned(3);
    failed.completed.store(1, Relaxed);
    failed.cancel(); // 发布失败已经排队，方才点取消不改变失败类别。
    begin(failed);
    let error = "分片 doc_002.md 无法发布；本次已写入 1 片";
    assert!(dispatch(&pump, &ui, Event::Failed(error.into())));
    assert!(ui.get_status().contains("失败"));
    assert!(ui.metrics.borrow().contains("已处理 1 / 3"));
    assert_eq!(ui.error_text.borrow().as_str(), error);

    let succeeded = Arc::new(Control::default());
    succeeded.set_planned(3);
    succeeded.completed.store(3, Relaxed);
    begin(succeeded);
    pump.state.borrow_mut().close_after = true;
    assert!(dispatch(&pump, &ui, Event::MdDone("合并完成".into())));
    assert!(ui.metrics.borrow().contains("已处理 3 / 3"));
    assert_eq!(ui.get_status(), "合并完成");
    assert_eq!(effects(&ui), [Effect::Quit]);
}

#[test]
fn md_terminal_without_planned_work_replaces_running_metrics() {
    for (planned, event, outcome) in [
        (
            Some(0),
            Event::MdDone("输入文件为空".into()),
            "输入文件为空",
        ),
        (None, Event::MdDone("没有 .md 文件".into()), "没有 .md 文件"),
        (None, Event::Failed("无法读取目录".into()), "失败"),
    ] {
        let (pump, ui) = fixture();
        let control = Arc::new(Control::default());
        if let Some(total) = planned {
            control.set_planned(total);
        }
        {
            let mut state = pump.state.borrow_mut();
            state.control = Some(control);
            state.runtime = RuntimeMode::Md;
            state.tool = Tool::Md;
        }
        ui.set_active_page(PageKey::Md);
        ui.set_busy(true);
        pump.refresh_runtime(&ui);
        dispatch(&pump, &ui, event);
        assert!(ui.get_status().contains(outcome));
        assert!(!ui.get_metrics().contains("正在"));
        assert!(ui.get_metrics().contains("耗时"));
        assert!(ui.progress_note.borrow().is_empty());
        assert!(!ui.get_busy());
    }
}

#[test]
fn runtime_progress_uses_only_real_counts_and_selected_pending_denominator() {
    let (pump, ui) = fixture();
    ui.set_busy(true);
    pump.refresh_runtime(&ui);
    assert_eq!(ui.progress_note.borrow().as_str(), "准备中");

    let control = Arc::new(Control::default());
    control.read_bytes.store(2048, Relaxed);
    control.scanned.store(5, Relaxed);
    control.completed.store(2, Relaxed);
    pump.state.borrow_mut().control = Some(control.clone());
    pump.refresh_runtime(&ui);
    assert_eq!(*ui.progress.borrow(), -1.0);
    assert!(ui.progress_note.borrow().contains("已扫描 5 个文件"));
    assert!(ui.metrics.borrow().contains("平均读取"));

    {
        let mut state = pump.state.borrow_mut();
        state.applying = true;
        state.planned = 8;
    }
    pump.refresh_runtime(&ui);
    assert_eq!(ui.progress_note.borrow().as_str(), "文件操作 2 / 8 项");
    control.set_planned(2);
    pump.refresh_runtime(&ui);
    assert_eq!(*ui.progress.borrow(), 1.0);
    assert_eq!(ui.progress_note.borrow().as_str(), "文件操作 2 / 2 项");
    control.set_planned(0);
    pump.refresh_runtime(&ui);
    assert_eq!(ui.progress_note.borrow().as_str(), "没有待执行的计划项");
    {
        let mut state = pump.state.borrow_mut();
        state.applying = false;
        state.extracting = true;
        state.runtime = RuntimeMode::Extract;
        state.tool = Tool::Extract;
    }
    pump.refresh_runtime(&ui);
    assert!(ui.metrics.borrow().contains("解压中：已处理 2 包"));
    assert!(ui.progress_note.borrow().is_empty());
    pump.state.borrow_mut().runtime = RuntimeMode::Md;
    let control = Arc::new(Control::default());
    control.scanned.store(4, Relaxed);
    pump.state.borrow_mut().control = Some(control.clone());
    pump.refresh_runtime(&ui);
    assert!(ui.progress_note.borrow().is_empty());
    assert!(ui.get_metrics().contains("已找到 4 个 Markdown 文件"));
    ui.set_busy(false);
    control.completed.store(9, Relaxed);
    let metrics = ui.metrics.borrow().clone();
    pump.refresh_runtime(&ui);
    assert_eq!(*ui.metrics.borrow(), metrics);
}

#[test]
fn visible_log_catches_up_in_reverse_order_and_failed_terminal_bypasses_throttle() {
    let (pump, ui) = fixture();
    let now = std::time::Instant::now();
    pump.log_refreshed.set(now);
    send(&pump, Event::Log("开始扫描".into()));
    pump.run_with_clock(&ui, || now);
    assert!(ui.log_text.borrow().is_empty());
    assert!(pump.log_dirty.get());
    ui.set_panel(2);
    send(&pump, Event::Failed("扫描失败".into()));
    pump.run_with_clock(&ui, || now);
    assert_eq!(ui.log_text.borrow().as_str(), "扫描失败\n开始扫描");
    assert!(!pump.log_dirty.get());
}

#[test]
fn maintenance_deadline_ignores_hidden_log_and_uses_earliest_due_source() {
    use super::super::LOG_REFRESH_MIN;
    let (pump, ui) = fixture();
    let now = std::time::Instant::now();
    pump.log_refreshed.set(now);
    send(&pump, Event::Log("需要上屏的日志".into()));
    pump.run_with_clock(&ui, || now);
    assert_eq!(pump.next_maintenance(&ui, None), None);
    ui.set_panel(2);
    let log_due = now + LOG_REFRESH_MIN;
    assert_eq!(pump.next_maintenance(&ui, None), Some(log_due));
    assert_eq!(pump.next_maintenance(&ui, Some(now)), Some(now));
    pump.run_with_clock(&ui, || log_due);
    assert_eq!(ui.log_text.borrow().as_str(), "需要上屏的日志");
    assert_eq!(pump.next_maintenance(&ui, Some(log_due)), Some(log_due));
}

#[test]
fn visible_log_displays_latest_three_hundred_records_with_failure_at_top() {
    let (pump, _) = fixture();
    let pump = Rc::new(pump);
    let ui = crate::gui::model_fixture::model();
    ui.set_active_page(PageKey::Git);
    ui.set_busy(true);
    pump.state.borrow_mut().runtime = RuntimeMode::Git;
    for i in 0..300 {
        send(&pump, Event::Log(format!("运行记录 {i}")));
    }
    let driver = pump.install(&ui);
    assert!(ui.get_log_text().starts_with("运行记录 255\n"));
    assert!(ui.get_busy());
    send(&pump, Event::Failed("任务发生错误".into()));
    driver.run();
    assert!(!ui.get_busy());
    let text = ui.get_log_text();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("任务发生错误"));
    assert_eq!(lines.next(), Some("运行记录 299"));
    assert_eq!(lines.clone().count(), 298);
    assert_eq!(lines.last(), Some("运行记录 1"));
}

#[test]
fn driver_polls_while_busy_and_stops_after_processing_terminal_in_same_turn() {
    use super::super::{PumpSchedule, TimerChange, RUN_REFRESH};
    use std::time::{Duration, Instant};

    let (pump, ui) = fixture();
    let schedule = PumpSchedule::default();
    let now = Instant::now();
    let mut timers = Vec::new();
    ui.set_active_page(PageKey::CodeAgent);
    ui.credential_visible.set(true);
    ui.set_busy(true);
    ui.sharing_deadline.set(Some(now + Duration::from_secs(2)));
    pump.run_scheduled(
        &ui,
        &schedule,
        || now,
        || false,
        |change| timers.push(change),
    );
    assert_eq!(
        timers,
        [
            TimerChange::StartProgress(RUN_REFRESH),
            TimerChange::StartMaintenance(Duration::from_secs(2))
        ]
    );
    assert_eq!(effects(&ui), [Effect::ObserveCodeAgent(true)]);

    timers.clear();
    pump.run_scheduled(
        &ui,
        &schedule,
        || now,
        || true,
        |change| timers.push(change),
    );
    assert!(timers.is_empty());
    assert!(effects(&ui).is_empty());

    ui.set_active_page(PageKey::Git);
    ui.sharing_deadline.set(None);
    send(&pump, Event::Failed("当前任务已结束".into()));
    pump.run_scheduled(
        &ui,
        &schedule,
        || now,
        || true,
        |change| timers.push(change),
    );
    assert_eq!(
        timers,
        [TimerChange::StopProgress, TimerChange::StopMaintenance]
    );
    assert_eq!(effects(&ui), [Effect::ObserveCodeAgent(false)]);
    assert!(!ui.get_busy());
    assert_eq!(ui.error_text.borrow().as_str(), "当前任务已结束");
}

#[test]
fn driver_rearms_fired_maintenance_without_waiting_for_another_event() {
    use super::super::{PumpSchedule, TimerChange};
    use std::time::{Duration, Instant};

    let (pump, ui) = fixture();
    let schedule = PumpSchedule::default();
    let now = Instant::now();
    let interval = Duration::from_secs(2);
    let due = now + interval;
    let mut timers = Vec::new();
    ui.sharing_deadline.set(Some(due));
    pump.run_scheduled(
        &ui,
        &schedule,
        || now,
        || false,
        |change| timers.push(change),
    );
    assert_eq!(timers, [TimerChange::StartMaintenance(interval)]);

    // 回调已被消费，但后台仍有待处理的维护工作；无需等待新的界面消息。
    schedule.maintenance_fired();
    timers.clear();
    pump.run_scheduled(
        &ui,
        &schedule,
        || due + interval,
        || false,
        |change| timers.push(change),
    );
    assert_eq!(timers, [TimerChange::StartMaintenance(Duration::ZERO)]);
    assert!(effects(&ui).is_empty());
}

#[test]
fn extract_log_waits_for_visible_panel_even_if_its_refresh_budget_has_elapsed() {
    use super::super::LOG_REFRESH_MIN;
    use std::time::Instant;

    let (pump, ui) = fixture();
    let now = Instant::now();
    pump.log_refreshed.set(now);
    pump.state.borrow_mut().runtime = RuntimeMode::Extract;
    ui.set_active_page(PageKey::Extract);
    ui.set_panel(2);
    send(&pump, Event::Log("解压已处理第一个包".into()));
    pump.run_with_clock(&ui, || now + LOG_REFRESH_MIN);
    assert!(ui.log_text.borrow().is_empty());

    ui.set_active_page(PageKey::About);
    pump.run_with_clock(&ui, || now + LOG_REFRESH_MIN);
    assert!(ui.log_text.borrow().is_empty());

    ui.set_active_page(PageKey::Extract);
    ui.set_panel(1);
    pump.run_with_clock(&ui, || now + LOG_REFRESH_MIN);
    assert_eq!(ui.log_text.borrow().as_str(), "解压已处理第一个包");
}

#[test]
fn background_analysis_completion_does_not_switch_current_tool_or_show_stale_plan_rows() {
    use super::super::super::{ui_state::invalidate, PlanRow, VecModel};
    use slint::Model;

    let (pump, ui) = fixture();
    pump.state.borrow_mut().tool = Tool::Md;
    ui.set_active_page(PageKey::Md);
    ui.set_panel(0);
    invalidate(&ui, &pump.state.borrow());
    let md_status = ui.get_status();
    assert!(md_status.contains("输入目录") && md_status.contains(".md 文件"));
    ui.set_plans(
        Rc::new(VecModel::from(vec![PlanRow {
            id: "42".into(),
            ..PlanRow::default()
        }]))
        .into(),
    );
    ui.set_ready(true);
    ui.set_busy(true);
    assert!(dispatch(
        &pump,
        &ui,
        Event::Ready("后台整理计划".into(), Summary::default()),
    ));
    assert_eq!(ui.get_active_page(), PageKey::Md);
    assert_eq!(ui.get_panel(), 0);
    assert_eq!(ui.get_status(), md_status);
    assert!(!ui.get_ready());
    assert_eq!(ui.get_plans().row_count(), 0);
}
