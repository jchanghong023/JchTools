use super::super::super::{
    fail_list::{FailItem, FailPage},
    ui_state::{
        apply_idle_directory_messages, apply_theme, invalidate, refresh_scope_notice,
        reset_tool_list, sync_ready_after_directory,
    },
    Config, FailChannelMsg, IdleDirectoryMessage, IdleDirectoryRequest, PageKey, RuntimeMode, Tool,
};
use super::*;
use jchtools_ui::ToolCategory;
use slint::Model;

#[test]
fn tool_switch_preserves_running_status_and_uses_current_tool_idle_language() {
    let (pump, ui) = fixture();
    let mut state = pump.state.borrow_mut();
    for (tool, keyword) in [
        (Tool::Organizer, "需要整理"),
        (Tool::Extract, "需要解压"),
        (Tool::Md, "拆分请选择 .md 文件"),
        (Tool::Git, "Git 仓库"),
        (Tool::MarkdownConverter, "选择输入输出"),
        (Tool::SnapOcr, "配置热键"),
        (Tool::CodeAgent, "维护本地 Token"),
        (Tool::ScheduledTasks, "独立后台运行"),
        (Tool::CrossClipboard, "可信私有仓库"),
        (Tool::Meeting, "北京时间"),
        (Tool::SystemPressure, "需手动开始"),
        (Tool::WeLinkForwarding, "需手动启动"),
        #[cfg(windows)]
        (Tool::RedZoneClipboard, "不停止监听"),
    ] {
        state.tool = tool;
        ui.set_ready(true);
        invalidate(&ui, &state);
        assert!(ui.get_status().contains(keyword));
        assert!(!*ui.ready.borrow());
    }
    assert!(effects(&ui).is_empty());
    state.tool = Tool::Organizer;
    ui.set_has_task(true);
    invalidate(&ui, &state);
    assert!(ui.get_status().contains("重新分析"));
    ui.set_busy(true);
    ui.set_status("正在整理 43 项".into());
    sync_ready_after_directory(&ui, &state, &pump.out);
    invalidate(&ui, &state);
    assert_eq!(ui.get_status(), "正在整理 43 项");
    assert!(effects(&ui).is_empty());
}

#[test]
fn directory_reply_needs_current_generation_path_tool_and_idle_workflow() {
    let (pump, ui) = fixture();
    let mut state = pump.state.borrow_mut();
    *ui.directory.borrow_mut() = "旧目录".into();
    invalidate(&ui, &state);
    let old = state.idle_directory_generation.get();
    *ui.directory.borrow_mut() = "最新目录".into();
    invalidate(&ui, &state);
    let current = state.idle_directory_generation.get();
    assert_eq!(effects(&ui), [Effect::ProbeDirectory]);
    assert_eq!(
        state
            .idle_directory_queue
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .unwrap()
            .directory,
        "最新目录"
    );
    let reply = |generation, directory: &str, tool, exists| {
        state
            .idle_directory_sender
            .send(IdleDirectoryMessage {
                request: IdleDirectoryRequest {
                    generation,
                    directory: directory.into(),
                    tool,
                },
                exists,
            })
            .unwrap();
    };
    reply(old, "最新目录", Tool::Organizer, true);
    reply(current, "旧目录", Tool::Organizer, true);
    reply(current, "最新目录", Tool::Git, true);
    apply_idle_directory_messages(&ui, &state);
    assert_eq!(ui.get_status(), "正在检查目录…");
    ui.set_busy(true);
    reply(current, "最新目录", Tool::Organizer, false);
    apply_idle_directory_messages(&ui, &state);
    assert_eq!(ui.get_status(), "正在检查目录…");
    ui.set_busy(false);
    reply(current, "最新目录", Tool::Organizer, false);
    apply_idle_directory_messages(&ui, &state);
    assert!(ui.get_status().contains("目录不存在或无法访问"));

    *ui.md_input_dir.borrow_mut() = "最新目录".into();
    *ui.git_repo.borrow_mut() = "最新目录".into();
    for (tool, expected) in [
        (Tool::Organizer, "分析」只读"),
        (Tool::Md, "目录已就绪"),
        (Tool::Git, "目录已就绪"),
        (Tool::Extract, "先弹一次确认"),
    ] {
        state.tool = tool;
        invalidate(&ui, &state);
        let generation = state.idle_directory_generation.get();
        state
            .idle_directory_sender
            .send(IdleDirectoryMessage {
                request: IdleDirectoryRequest {
                    generation,
                    directory: "最新目录".into(),
                    tool,
                },
                exists: true,
            })
            .unwrap();
        apply_idle_directory_messages(&ui, &state);
        assert!(ui.get_status().contains(expected));
    }
}

#[test]
fn md_and_git_probe_only_their_own_input_and_ignore_replaced_paths() {
    let (pump, ui) = fixture();
    let mut state = pump.state.borrow_mut();
    ui.set_directory("解压目录".into());
    for (tool, field, path, prompt) in [
        (Tool::Md, &ui.md_input_dir, "合并目录", "合并请选择输入目录"),
        (Tool::Git, &ui.git_repo, "仓库目录", "Git 仓库"),
    ] {
        state.tool = tool;
        invalidate(&ui, &state);
        assert!(ui.get_status().contains(prompt));
        *field.borrow_mut() = path.into();
        invalidate(&ui, &state);
        let request = state
            .idle_directory_queue
            .lock()
            .unwrap()
            .pending
            .take()
            .unwrap();
        assert_eq!(request.directory, path);
        *field.borrow_mut() = "已更改".into();
        state
            .idle_directory_sender
            .send(IdleDirectoryMessage {
                request,
                exists: true,
            })
            .unwrap();
        apply_idle_directory_messages(&ui, &state);
        assert_eq!(ui.get_status(), "正在检查目录…");
        let latest = state
            .idle_directory_queue
            .lock()
            .unwrap()
            .pending
            .take()
            .unwrap();
        assert_eq!(latest.directory, "已更改");
        state
            .idle_directory_sender
            .send(IdleDirectoryMessage {
                request: latest,
                exists: false,
            })
            .unwrap();
        apply_idle_directory_messages(&ui, &state);
        assert!(ui.get_status().contains("目录不存在或无法访问"));
    }
}

#[test]
fn invalid_organizer_rules_replace_ready_status_until_corrected() {
    let (pump, ui) = fixture();
    let mut state = pump.state.borrow_mut();
    state.tool = Tool::Organizer;
    state
        .invalid_rule_inputs
        .insert("hash_workers".into(), "abc".into());
    *ui.directory.borrow_mut() = "资料目录".into();
    invalidate(&ui, &state);
    assert!(
        ui.get_status().starts_with("规则需修正"),
        "{}",
        ui.get_status()
    );
    assert!(ui.get_status().contains("哈希并行线程"));
    assert!(!ui.get_status().contains("随时可以开始"));
    assert!(!*ui.ready.borrow());
    assert!(effects(&ui).is_empty(), "规则非法时不得发起目录就绪检查");
    state.invalid_rule_inputs.clear();
    invalidate(&ui, &state);
    let generation = state.idle_directory_generation.get();
    state
        .idle_directory_sender
        .send(IdleDirectoryMessage {
            request: IdleDirectoryRequest {
                generation,
                directory: "资料目录".into(),
                tool: Tool::Organizer,
            },
            exists: true,
        })
        .unwrap();
    apply_idle_directory_messages(&ui, &state);
    assert!(ui.get_status().contains("分析」只读"));
    assert!(!ui.get_status().contains("规则需修正"));
}

#[test]
fn existing_organizer_plan_rechecks_readiness_instead_of_clearing_it() {
    let (pump, ui) = fixture();
    let mut state = pump.state.borrow_mut();
    ui.set_has_task(true);
    ui.set_ready(true);
    *ui.directory.borrow_mut() = "资料目录".into();
    state.task = Some("尚可执行的计划".into());
    sync_ready_after_directory(&ui, &state, &pump.out);
    assert!(!*ui.ready.borrow());
    assert!(ui.get_has_task() && state.readiness_status_pending.get());
    assert_eq!(
        effects(&ui),
        [Effect::LoadPlan {
            path: "尚可执行的计划".into(),
            directory: "资料目录".into(),
            page: None,
            summary: false
        }]
    );
    state.task = None;
    sync_ready_after_directory(&ui, &state, &pump.out);
    assert!(ui.get_status().contains("重新分析"));
}

#[test]
fn restoring_default_scope_clears_only_its_own_notice() {
    let (_, ui) = fixture();
    let default_scope = Config {
        recursive: true,
        include_hidden: true,
        include_system: true,
        exclusions: " \n".into(),
        ..Config::default()
    };
    let restricted = Config {
        recursive: false,
        include_hidden: false,
        include_system: false,
        exclusions: "cache".into(),
        ..default_scope.clone()
    };
    refresh_scope_notice(&ui, &restricted);
    let text = ui.get_notice_text();
    for part in [
        "子目录",
        "隐藏属性",
        "系统属性",
        "排除路径",
        "Git 目录仍始终整树排除",
    ] {
        assert!(text.contains(part));
    }
    refresh_scope_notice(&ui, &default_scope);
    assert!(ui.get_notice_text().is_empty());
    ui.set_notice_text("该任务已取消".into());
    refresh_scope_notice(&ui, &default_scope);
    assert_eq!(ui.get_notice_text(), "该任务已取消");
}

#[test]
fn theme_uses_system_for_unknown_setting_and_tool_reset_restores_searchable_catalog() {
    let (pump, ui) = fixture();
    for (theme, index) in [("light", 1), ("dark", 2), ("unknown", 0)] {
        pump.state.borrow_mut().config.theme = theme.into();
        apply_theme(&ui, &pump.state.borrow());
        assert_eq!(*ui.theme.borrow(), index);
    }
    ui.set_tool_search("解压".into());
    reset_tool_list(&ui);
    assert!(ui.tool_search.borrow().is_empty());
    let tools = ui.tools.borrow();
    assert!(tools
        .iter()
        .any(|row| row.page == PageKey::Organizer && row.name == "目录整理"));
    assert!(tools
        .iter()
        .any(|row| row.page == PageKey::Extract && row.category == ToolCategory::Files));
}

fn fail_page(
    generation: u64,
    task: &str,
    page: usize,
    more: bool,
    error: Option<&str>,
) -> FailChannelMsg {
    FailChannelMsg::Page(FailPage {
        task: task.into(),
        generation,
        page,
        total: u64::MAX,
        has_more: more,
        last_id: 179,
        error: error.map(str::to_string),
        items: vec![FailItem {
            stage: "未完全解开",
            source: "坏包.zip".into(),
            reason: "CRC 不匹配".into(),
            target: String::new(),
        }],
    })
}

fn fail(pump: &UiPump, ui: &MemoryView, message: FailChannelMsg) {
    pump.state.borrow().fail_sender.send(message).unwrap();
    pump.apply_fail_messages(ui);
}

#[test]
fn failure_page_keeps_current_cursor_and_ignores_stale_task_results() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::Extract);
    ui.set_panel(2);
    pump.state.borrow_mut().extract_generation = 3;
    fail(&pump, &ui, FailChannelMsg::TaskFound("旧解压".into(), 2));
    assert!(!ui.get_fail_ready());
    fail(&pump, &ui, FailChannelMsg::TaskFound("解压".into(), 3));
    assert_eq!(effects(&ui), [Effect::FailPage(0)]);
    let generation = pump.state.borrow().fail_gen;
    fail(
        &pump,
        &ui,
        fail_page(generation - 1, "解压", 3, false, Some("旧查询错误")),
    );
    fail(
        &pump,
        &ui,
        fail_page(generation, "旧解压", 3, false, Some("旧任务错误")),
    );
    assert!(ui.error_text.borrow().is_empty());
    assert_eq!(ui.fail_page_label.borrow().as_str(), "加载中…");

    fail(&pump, &ui, fail_page(generation, "解压", 0, true, None));
    let row = ui.fail_rows.borrow().row_data(0).unwrap();
    assert_eq!(row.source, "坏包.zip");
    assert_eq!(row.reason, "CRC 不匹配");
    assert!(row.target.is_empty());
    assert_eq!(*ui.fail_total.borrow(), i32::MAX);
    assert_eq!(pump.state.borrow().fail_page_starts, [0, 179]);
    fail(&pump, &ui, fail_page(generation, "解压", 1, false, None));
    fail(&pump, &ui, FailChannelMsg::TaskFound("解压".into(), 3));
    assert_eq!(
        ui.fail_page_label.borrow().as_str(),
        "第 2 页 · 每页最多 100 项"
    );
    assert!(effects(&ui).is_empty());
    fail(
        &pump,
        &ui,
        fail_page(generation, "解压", 2, false, Some("分页读取失败")),
    );
    assert!(ui.get_error_text().is_empty());
    assert!(ui.get_fail_page_label().contains("分页读取失败"));
    assert!(*ui.fail_prev_enabled.borrow() && !*ui.fail_next_enabled.borrow());
    assert_eq!(pump.state.borrow().fail_page, 1);
}

#[test]
fn refresh_only_fetches_visible_current_page_during_extract() {
    let (pump, ui) = fixture();
    ui.set_active_page(PageKey::Extract);
    ui.set_panel(2);
    let now = std::time::Instant::now() + super::super::FAIL_REFRESH_MIN;
    pump.refresh_fail_list(&ui, || now);
    assert!(effects(&ui).is_empty());
    ui.set_busy(true);
    // 上次的解压任务仍可查看，但正在运行的目录整理不能触发解压库轮询。
    pump.state.borrow_mut().extract_task = Some("解压".into());
    pump.refresh_fail_list(&ui, || now);
    assert!(effects(&ui).is_empty());
    {
        let mut state = pump.state.borrow_mut();
        state.runtime = RuntimeMode::Extract;
        state.fail_page = 2;
        state.fail_requested_page = 2;
    }
    pump.refresh_fail_list(&ui, || now);
    assert_eq!(effects(&ui), [Effect::FailPage(2)]);
    pump.refresh_fail_list(&ui, || now);
    assert!(effects(&ui).is_empty());
}
