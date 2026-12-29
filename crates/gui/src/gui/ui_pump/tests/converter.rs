use super::super::super::{markdown, PageKey, RuntimeMode};
use super::*;
use std::sync::{atomic::AtomicBool, Arc};

fn status(pump: &UiPump, ui: &MemoryView, message: &str) {
    dispatch(pump, ui, Event::Status(message.into()));
}

#[test]
fn converter_protocol_keeps_real_batch_count_and_logs_only_relevant_results() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::MarkdownConverter);
    status(&pump, &ui, "CONVERTER_STARTED|6");
    assert_eq!(ui.convert_progress_note.borrow().as_str(), "0 / 6");
    status(&pump, &ui, "CONVERTER_STARTED|bad");
    status(&pump, &ui, "CONVERTER_FILE_STARTED|3|6|60|手册.pdf");
    assert_eq!(ui.convert_progress_note.borrow().as_str(), "2 / 6");
    assert_eq!(pump.state.borrow().convert_counts.skipped, 2);
    assert!(ui.convert_metrics.borrow().contains("正在处理 手册.pdf"));
    status(&pump, &ui, "CONVERTER_FILE_STARTED|bad|90|60|不应替换");
    assert_eq!(pump.state.borrow().convert_current, "手册.pdf");
    status(
        &pump,
        &ui,
        "CONVERTER_FILE_FINISHED|1|0|0|手册.pdf|第 3 页无法读取",
    );
    assert_eq!(ui.convert_progress_note.borrow().as_str(), "3 / 6");
    assert!(ui
        .convert_log_text
        .borrow()
        .contains("部分提取：手册.pdf · 第 3 页无法读取"));
    status(&pump, &ui, "CONVERTER_FILE_FINISHED|0|1|0|规范.docx|");
    assert_eq!(ui.convert_metrics.borrow().as_str(), "已完成：规范.docx");
    assert!(!ui.convert_log_text.borrow().contains("规范.docx"));
    status(&pump, &ui, "CONVERTER_FILE_FINISHED|0|0|0|损坏.docx|不支持");
    assert!(ui.convert_log_text.borrow().contains("失败：损坏.docx"));
    status(&pump, &ui, "CONVERTER_FILE_STARTED|6|6|60|在途.pdf");
    status(&pump, &ui, "CONVERTER_FILE_CANCELLED|在途.pdf");
    assert_eq!(ui.convert_progress_note.borrow().as_str(), "5 / 6");
    assert!(ui.convert_log_text.borrow().contains("未完成结果不提交"));
    let state = pump.state.borrow();
    assert_eq!(
        (
            state.convert_counts.success,
            state.convert_counts.partial,
            state.convert_counts.failed
        ),
        (1, 1, 1)
    );
    assert!(state.convert_current.is_empty());
}

#[test]
fn readiness_accepts_only_latest_matching_check_and_defers_during_task() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::MarkdownConverter);
    {
        let mut state = pump.state.borrow_mut();
        state.asset_checks.convert_pending = [Some(1), Some(2)];
        state.asset_checks.convert_active = Some(2);
        state.convert_readiness_generation = 2;
    }
    status(&pump, &ui, "CONVERTER_READINESS|1|0|旧目录失败");
    assert!(ui.convert_detail_text.borrow().is_empty());
    ui.set_busy(true);
    status(&pump, &ui, "CONVERTER_READINESS|2|1|");
    assert!(!*ui.convert_ready.borrow());
    assert!(pump.state.borrow().convert_readiness_missed);
    pump.run_with_clock(&ui, std::time::Instant::now);
    assert!(effects(&ui).is_empty());
    ui.set_busy(false);
    ui.set_snap_initializing(true);
    pump.run_with_clock(&ui, std::time::Instant::now);
    assert_eq!(effects(&ui), [Effect::CheckMarkdown]);
    pump.run_with_clock(&ui, std::time::Instant::now);
    assert!(effects(&ui).is_empty());

    pump.state.borrow_mut().asset_checks.convert_active = None;
    status(&pump, &ui, "CONVERTER_READINESS|2|0|缺少组件|具体组件");
    assert_eq!(
        ui.convert_detail_text.borrow().as_str(),
        "缺少组件|具体组件"
    );
    ui.set_convert_detail_open(true);
    status(&pump, &ui, "CONVERTER_READINESS|2|1|");
    assert!(*ui.convert_ready.borrow());
    assert!(!*ui.convert_detail_open.borrow());
    assert!(ui.convert_detail_text.borrow().is_empty());
}

fn preflight(pump: &UiPump, ui: &MemoryView, with_options: bool) {
    let mut state = pump.state.borrow_mut();
    state.convert_preflight_generation += 1;
    state.convert_preparing = true;
    state.convert_pending_options = with_options.then(|| {
        markdown::Options::directory(
            "输入".into(),
            "输出".into(),
            false,
            vec![markdown::FormatGroup::Other],
            12,
        )
    });
    state.convert_cancel = Some(Arc::new(AtomicBool::new(false)));
    ui.set_convert_preparing(true);
}

#[test]
fn preflight_stale_results_do_not_consume_options_and_closing_prevents_launch() {
    let (pump, ui) = fixture();
    preflight(&pump, &ui, true);
    status(&pump, &ui, "CONVERTER_PREFLIGHT|0|1|");
    assert!(ui.get_convert_preparing());
    assert!(pump.state.borrow().convert_pending_options.is_some());
    assert!(effects(&ui).is_empty());
    status(&pump, &ui, "CONVERTER_PREFLIGHT|1|1|");
    assert!(!ui.get_convert_preparing());
    assert_eq!(effects(&ui), [Effect::LaunchMarkdown]);

    preflight(&pump, &ui, true);
    ui.set_busy(true);
    status(&pump, &ui, "CONVERTER_PREFLIGHT|2|1|");
    assert!(ui.convert_status.borrow().contains("稍后重新开始"));
    assert!(pump.state.borrow().convert_cancel.is_none());
    assert!(effects(&ui).is_empty());
    ui.set_busy(false);

    preflight(&pump, &ui, true);
    pump.state.borrow_mut().close_after = true;
    status(&pump, &ui, "CONVERTER_PREFLIGHT|3|1|");
    assert!(ui.convert_status.borrow().contains("随后关闭"));
    assert_eq!(effects(&ui), [Effect::Quit]);

    preflight(&pump, &ui, false);
    status(&pump, &ui, "CONVERTER_PREFLIGHT|4|1|");
    assert!(pump.state.borrow().convert_cancel.is_none());
    assert!(effects(&ui).is_empty());
}

#[test]
fn queued_preflight_success_cannot_start_after_the_user_cancels() {
    let (pump, ui) = fixture();
    preflight(&pump, &ui, true);
    send(&pump, Event::Status("CONVERTER_PREFLIGHT|1|1|".into()));
    pump.state
        .borrow()
        .convert_cancel
        .as_ref()
        .unwrap()
        .store(true, std::sync::atomic::Ordering::Release);
    pump.drain(&ui);
    assert_eq!(
        ui.convert_status.borrow().as_str(),
        "检查已取消，可稍后重试"
    );
    assert!(!ui.get_convert_preparing());
    assert!(!effects(&ui).contains(&Effect::LaunchMarkdown));
    assert!(pump.state.borrow().convert_cancel.is_none());
}

#[test]
fn converter_preflight_does_not_overrun_an_md_overwrite_confirmation() {
    let (pump, ui) = fixture();
    preflight(&pump, &ui, true);
    ui.set_confirm_kind(4);
    status(&pump, &ui, "CONVERTER_PREFLIGHT|1|1|");
    assert_eq!(ui.get_confirm_kind(), 4);
    assert!(ui.convert_status.borrow().contains("稍后重新开始"));
    assert!(effects(&ui).is_empty());
}

#[test]
fn preflight_success_during_tray_shutdown_cannot_start_a_conversion() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::MarkdownConverter);
    preflight(&pump, &ui, true);

    send(&pump, Event::Status("CONVERTER_PREFLIGHT|1|1|".into()));
    ui.stopping.set(true);
    pump.drain(&ui);

    assert!(
        effects(&ui).is_empty(),
        "托盘退出期间不得开始转换或由前台单独退出"
    );
    assert!(!ui.get_convert_preparing());
    assert!(ui.convert_status.borrow().contains("随后关闭"));
}

#[test]
fn preflight_distinguishes_cancel_from_failure_on_and_off_converter_page() {
    let (pump, ui) = fixture();
    preflight(&pump, &ui, true);
    status(&pump, &ui, "CONVERTER_PREFLIGHT|1|0|用户取消检查");
    assert_eq!(
        ui.convert_status.borrow().as_str(),
        "检查已取消，可稍后重试"
    );
    assert!(ui.error_text.borrow().is_empty());
    preflight(&pump, &ui, true);
    status(
        &pump,
        &ui,
        "CONVERTER_PREFLIGHT|2|0|目录不可访问|需重新选择",
    );
    assert_eq!(
        ui.convert_detail_text.borrow().as_str(),
        "目录不可访问|需重新选择"
    );
    assert!(ui.error_text.borrow().is_empty());
    preflight(&pump, &ui, true);
    ui.set_active_page(PageKey::MarkdownConverter);
    status(&pump, &ui, "CONVERTER_PREFLIGHT|3|0|输出不可写");
    assert_eq!(ui.error_text.borrow().as_str(), "输出不可写");
    assert!(!ui.get_convert_preparing());
}

#[test]
fn converter_terminal_classifies_stopping_and_results_independently() {
    for (wire, label, main_label, progress) in [
        ("4|0|0|2|1|0|0|0|0", "转换完成", "已完成", 1.0),
        ("4|1|0|2|1|0|0|0|0", "转换部分失败", "部分失败", 1.0),
        ("0|0|0|2|1|0|4|0|0", "快速提取完成", "快速提取完成", 1.0),
        (
            "4|0|1|2|1|1|0|0|0",
            "已停止，转换失败",
            "已停止，但存在转换失败",
            -1.0,
        ),
        (
            "4|0|0|2|1|1|0|0|0",
            "已停止",
            "已停止；已完成的输出保留",
            -1.0,
        ),
    ] {
        let (pump, ui) = fixture();
        ui.set_active_page(PageKey::MarkdownConverter);
        ui.set_busy(true);
        pump.state.borrow_mut().close_after = true;
        assert!(!dispatch(
            &pump,
            &ui,
            Event::MdDone(format!("CONVERTER_DONE|{wire}"))
        ));
        assert_eq!(ui.convert_status.borrow().as_str(), label);
        assert!(ui.get_status().contains(main_label));
        assert_eq!(*ui.convert_progress.borrow(), progress);
        assert!(ui
            .convert_metrics
            .borrow()
            .contains("已有结果跳过 2 · 重复结果跳过 1 · 未开始 0 · 总耗时"));
        assert!(ui.convert_log_text.borrow().contains(label));
        assert_eq!(effects(&ui), [Effect::Quit]);
    }

    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::MarkdownConverter);
    pump.state.borrow_mut().close_after = true;
    assert!(!dispatch(
        &pump,
        &ui,
        Event::MdDone("CONVERTER_FAIL|组件故障".into())
    ));
    assert_eq!(ui.error_text.borrow().as_str(), "组件故障");
    assert_eq!(ui.get_status(), "转 Markdown 失败，详情见进度与日志");
    assert!(ui.convert_log_text.borrow().contains("组件故障"));
    assert_eq!(effects(&ui), [Effect::Quit]);
}

#[test]
fn unconfirmed_conversion_keeps_real_progress_and_does_not_close() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::MarkdownConverter);
    ui.set_busy(true);
    pump.state.borrow_mut().close_after = true;
    status(&pump, &ui, "CONVERTER_STARTED|3");
    status(&pump, &ui, "CONVERTER_FILE_STARTED|1|3|60|当前.pdf");
    status(&pump, &ui, "CONVERTER_FILE_UNCONFIRMED|当前.pdf|连接中断");
    dispatch(
        &pump,
        &ui,
        Event::MdDone("CONVERTER_DONE|0|0|0|0|0|0|0|1|2".into()),
    );
    assert_eq!(*ui.convert_progress.borrow(), 0.0);
    assert!(ui.convert_status.borrow().contains("请求结果未知"));
    assert!(ui.convert_metrics.borrow().contains("未开始 2"));
    assert!(ui
        .convert_log_text
        .borrow()
        .contains("结果未确认：当前.pdf"));
    assert!(effects(&ui).is_empty());
}

#[test]
fn converter_runtime_and_logs_only_refresh_when_needed() {
    let (pump, ui) = fixture();
    ui.set_busy(true);
    pump.state.borrow_mut().runtime = RuntimeMode::MarkdownConverter;
    send(&pump, Event::Status("CONVERTER_LOG|扫描输入".into()));
    pump.run_with_clock(&ui, std::time::Instant::now);
    assert!(ui.convert_metrics.borrow().starts_with("已运行"));
    assert!(ui.convert_log_text.borrow().is_empty());
    assert!(ui.progress_note.borrow().contains("见转 Markdown 页"));
    ui.set_active_page(PageKey::MarkdownConverter);
    send(&pump, Event::Status("CONVERTER_SCAN|1|2".into()));
    pump.run_with_clock(&ui, std::time::Instant::now);
    assert!(ui
        .convert_metrics
        .borrow()
        .contains("正在规划输出 · 已发现 2 个匹配文件"));
    assert!(*ui.convert_progress.borrow() < 0.0);
    status(&pump, &ui, "CONVERTER_STARTED|2");
    send(
        &pump,
        Event::Status("CONVERTER_FILE_STARTED|1|2|60|合同.pdf".into()),
    );
    pump.run_with_clock(&ui, std::time::Instant::now);
    assert!(ui
        .convert_metrics
        .borrow()
        .starts_with("正在处理 合同.pdf · 耗时"));
    assert_eq!(ui.convert_log_text.borrow().as_str(), "扫描输入");
}

#[test]
fn background_converter_rechecks_organizer_plan_without_leaking_errors() {
    for result in [
        "CONVERTER_FAIL|组件故障",
        "CONVERTER_DONE|1|0|0|0|0|0|0|0|0",
    ] {
        let (pump, ui) = fixture();
        ui.set_active_page(PageKey::Organizer);
        ui.set_has_task(true);
        ui.set_busy(true);
        *ui.directory.borrow_mut() = "资料目录".into();
        {
            let mut state = pump.state.borrow_mut();
            state.runtime = RuntimeMode::MarkdownConverter;
            state.task = Some("整理计划".into());
        }
        pump.refresh_runtime(&ui);
        dispatch(&pump, &ui, Event::MdDone(result.into()));
        assert!(!ui.get_busy());
        assert!(ui.error_text.borrow().is_empty());
        assert!(ui.progress_note.borrow().is_empty());
        assert!(ui.task_feedback.borrow().contains("转 Markdown"));
        if result.starts_with("CONVERTER_FAIL") {
            assert!(ui.convert_log_text.borrow().contains("组件故障"));
        }
        assert_eq!(
            effects(&ui),
            [Effect::LoadPlan {
                path: "整理计划".into(),
                directory: "资料目录".into(),
                page: None,
                summary: false,
            }]
        );
    }
}

#[test]
fn background_converter_terminal_preserves_current_tools_status_but_saves_result() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::Git);
    ui.set_status("Git 仓库已就绪".into());
    ui.set_busy(true);
    assert!(!dispatch(
        &pump,
        &ui,
        Event::MdDone("CONVERTER_DONE|3|1|0|0|0|0|0|0|0".into()),
    ));
    assert_eq!(ui.get_status(), "Git 仓库已就绪");
    assert!(!ui.get_busy());
    assert_eq!(ui.convert_status.borrow().as_str(), "转换部分失败");
    assert!(ui.convert_log_text.borrow().contains("成功 3，部分提取 1"));
}
