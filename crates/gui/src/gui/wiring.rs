//! 同步回调总接线：wire_sync 与任务生命周期 wire_task_lifecycle（自 gui.rs 拆分）。
use super::task_flow::FileTaskLaunch;
use jchtools_file_core::control::ArchiveCount;
use jchtools_foundation::tool_catalog::tools;
use super::ui_pump::PumpView;
use super::ui_state::jobs::{self, Callback, Observers, Phase, Scope};
use super::{
    changed, confirm_md_override, extract_confirm_text, extract_engine,
    hint_for, invalid_number_error, invalidate_idle_directory, log_panel_text, mpsc,
    parse_capacity, patch_plan_row, patch_rule_row, pointer_position, refresh, registry,
    request_fail_page, reset_tool_list, retain_invalid_number, show_error,
    start_extract, start_markdown_readiness, start_task, sync_ready_after_directory, sync_rules,
    AppWindow, Arc, ComponentHandle, Config, Database, Duration, Event,
    EventSender, Ordering, PageKey, Path, PathBuf, PlanLoadSync, PlanQuery, Rc, RefCell, Result,
    RuntimeMode, State, Tool, ToolRow, VecModel, WindowDrag,
};

use slint::SharedString;
use std::{collections::HashMap, sync::atomic::AtomicBool};

pub(super) struct FileToolDraft {
    config: Config,
    invalid_rule_inputs: HashMap<String, String>,
}

pub(super) struct ToolHistory {
    status: SharedString,
    metrics: SharedString,
    log: SharedString,
    error: SharedString,
    notice: SharedString,
    progress: f32,
    progress_note: SharedString,
}

fn file_draft_slot(tool: Tool) -> Option<usize> {
    match tool {
        Tool::Organizer => Some(0),
        Tool::Extract => Some(1),
        _ => None,
    }
}

pub(super) const fn runtime_tool(runtime: RuntimeMode) -> Tool {
    match runtime {
        RuntimeMode::Organizer => Tool::Organizer,
        RuntimeMode::Extract => Tool::Extract,
        RuntimeMode::Md => Tool::Md,
        RuntimeMode::Git => Tool::Git,
        RuntimeMode::MarkdownConverter => Tool::MarkdownConverter,
    }
}

pub(super) fn record_file_terminal(
    ui: &impl PumpView,
    state: &mut State,
    runtime: RuntimeMode,
    out: &EventSender,
) {
    let tool = runtime_tool(runtime);
    let status = ui.get_status();
    let log: SharedString = log_panel_text(&state.logs).into();
    if ui.get_active_page() == registry::page_key(tool) {
        ui.set_log_text(log.clone());
    } else {
        ui.set_task_feedback(format!("{}：{status}", tool.descriptor().name).into());
    }
    state.tool_history.insert(
        tool.as_str(),
        ToolHistory {
            status,
            metrics: ui.get_metrics(),
            log,
            error: ui.get_error_text(),
            notice: ui.get_notice_text(),
            progress: ui.get_progress(),
            progress_note: ui.get_progress_note(),
        },
    );
    restore_after_background_task(ui, state, tool, out);
}

pub(super) fn restore_after_background_task(
    ui: &impl PumpView,
    state: &State,
    tool: Tool,
    out: &EventSender,
) {
    // 终态属于后台任务，切到其他工具后应显示当前工具的结果或目录提示。
    if state.tool != tool && ui.get_active_page() == registry::page_key(state.tool) {
        ui.set_error_text("".into());
        ui.set_notice_text("".into());
        if !restore_file_terminal(ui, state, state.tool) || state.tool == Tool::Organizer {
            sync_ready_after_directory(ui, state, out);
        }
    }
}

pub(super) fn forget_file_terminal(state: &mut State, runtime: RuntimeMode) {
    state.tool_history.remove(runtime_tool(runtime).as_str());
}

fn restore_file_terminal(ui: &impl PumpView, state: &State, tool: Tool) -> bool {
    if let Some(history) = state.tool_history.get(tool.as_str()) {
        ui.set_status(history.status.clone());
        ui.set_metrics(history.metrics.clone());
        ui.set_log_text(history.log.clone());
        ui.set_error_text(history.error.clone());
        ui.set_notice_text(history.notice.clone());
        ui.set_progress(history.progress);
        ui.set_progress_note(history.progress_note.clone());
        true
    } else {
        ui.set_log_text("".into());
        ui.set_metrics("尚未开始".into());
        ui.set_progress(-1.0);
        ui.set_progress_note("".into());
        false
    }
}

fn switch_tool_state(state: &mut State, tool: Tool) {
    if state.tool != tool {
        let theme = state.config.theme.clone();
        if let Some(index) = file_draft_slot(state.tool) {
            state.file_tool_drafts[index] = Some(FileToolDraft {
                config: std::mem::take(&mut state.config),
                invalid_rule_inputs: std::mem::take(&mut state.invalid_rule_inputs),
            });
        }
        if let Some(draft) =
            file_draft_slot(tool).and_then(|index| state.file_tool_drafts[index].take())
        {
            state.config = draft.config;
            state.invalid_rule_inputs = draft.invalid_rule_inputs;
        }
        state.config.theme = theme;
    }
    state.tool = tool;
    state.section = tool
        .sections()
        .first()
        .map_or_else(String::new, |first| (*first).to_string());
}

/// 工具切换同时复位共享视图并按当前输入重新校验整理计划。
fn apply_tool_switch(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
    tool: Tool,
    page_changed: impl FnOnce(),
) {
    // 点回工具时恢复全量列表：搜索过滤不得在切页后残留。
    reset_tool_list(ui);
    let previous = state.borrow().tool;
    if previous != tool {
        match previous {
            Tool::Organizer => ui.set_organizer_directory_draft(ui.get_directory()),
            Tool::Extract => ui.set_extract_directory_draft(ui.get_directory()),
            _ => {}
        }
        match tool {
            Tool::Organizer => ui.set_directory(ui.get_organizer_directory_draft()),
            Tool::Extract => ui.set_directory(ui.get_extract_directory_draft()),
            _ => {}
        }
    }
    ui.set_active_page_title(tool.descriptor().name.into());
    ui.set_active_page(registry::page_key(tool));
    // 全局提示属于当前页面；切换工具时不得把转换组件缺失详情
    // 残留到截图或旧工具页面。
    ui.set_error_text("".into());
    ui.set_notice_text("".into());
    ui.set_convert_detail_open(false);
    switch_tool_state(&mut state.borrow_mut(), tool);
    let has_terminal = if ui.get_busy() {
        let current = state.borrow();
        if tool == runtime_tool(current.runtime) {
            ui.set_log_text(log_panel_text(&current.logs).into());
        } else {
            ui.set_log_text("".into());
        }
        false
    } else {
        restore_file_terminal(ui, &state.borrow(), tool)
    };
    ui.set_section(0);
    // 面板页签集合同样随工具变化（目录整理 0–2、递归解压 0–1）：
    // 共享索引不重置会停在另一工具才有的面板，内容区整块空白（U-11）。
    ui.set_panel(0);
    // U-11：MD 整理回到默认子页「合并 MD」，不得停留在拆分子页。
    ui.set_md_subpage(0);
    if tool == Tool::MarkdownConverter {
        ui.set_convert_log_text(log_panel_text(&state.borrow().convert_logs).into());
    }
    page_changed();
    refresh(ui, &state.borrow());
    // 切工具不是规则或目录改动（C-10/R-04）：就绪计划按「任务+配置+目录」
    // 重算保持可执行，与目录重输同口径，而不是一律失效。
    if !has_terminal || tool == Tool::Organizer {
        sync_ready_after_directory(ui, &state.borrow(), out);
    }
}

/// request_extract_start 回调主体（自 wire_sync 抽出）：校验 + 确认框占位 +
/// 清点代际 + 后台清点线程。
/// tracing::Span::current() 仍在发起回调的界面线程上取值，语义不变。
fn begin_extract_count(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    launch: impl FnOnce(ExtractCountRequest),
) {
    let input = ui.get_directory();
    let request = extract_count_request(&mut state.borrow_mut(), ui.get_busy(), input.as_str());
    let request = match request {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(error) => {
            show_error(ui, error);
            return;
        }
    };
    let scope = super::ui_state::scope_notice(&request.config);
    let message = scope.map_or_else(
        || "正在清点压缩包…".to_owned(),
        |scope| format!("正在清点压缩包…\n{scope}"),
    );
    ui.set_confirm_text(extract_confirm_text(&message, input.as_str()).into());
    ui.set_acknowledge(false);
    ui.set_confirm_kind(1);
    // X-02：数量未知（清点进行中）不得允许确认；清点返回后在事件侧解除。
    ui.set_confirm_pending(true);
    launch(request);
}

fn spawn_extract_count(
    request: ExtractCountRequest,
    count: impl FnOnce(&Path, &Config, &AtomicBool, &dyn Fn(u64)) -> Result<ArchiveCount>
        + Send
        + 'static,
    progress: impl Fn(Event) + Send + 'static,
    deliver: impl FnOnce(Event) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let ExtractCountRequest {
        directory,
        config,
        generation,
        cancel,
    } = request;
    let parent = tracing::Span::current();
    std::thread::spawn(move || {
        let _parent = parent.enter();
        deliver(extract_count_event(generation, || {
            count(&directory, &config, &cancel, &|scanned| {
                progress(Event::ExtractCountProgress { generation, scanned });
            })
        }));
    })
}

struct ExtractCountRequest {
    directory: PathBuf,
    config: Config,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

pub(super) fn cancel_extract_count(state: &mut State) {
    if let Some(cancel) = state.extract_count_cancel.take() {
        cancel.store(true, Ordering::Release);
        state.extract_generation += 1;
    }
}

fn extract_count_request(
    state: &mut State,
    busy: bool,
    input: &str,
) -> Result<Option<ExtractCountRequest>> {
    if busy {
        return Ok(None);
    }
    if let Some(error) = invalid_number_error(state, Tool::Extract) {
        anyhow::bail!("{error}");
    }
    state.config.validate_extract()?;
    if input.is_empty() {
        anyhow::bail!("请先选择需要解压的目录");
    }
    // 成功发起的每次清点拥有独立代际，迟到的旧结果不得覆盖确认框。
    cancel_extract_count(state);
    state.extract_generation += 1;
    let cancel = Arc::new(AtomicBool::new(false));
    state.extract_count_cancel = Some(cancel.clone());
    Ok(Some(ExtractCountRequest {
        directory: input.into(),
        config: state.config.clone(),
        generation: state.extract_generation,
        cancel,
    }))
}

fn extract_count_event(
    generation: u64,
    count: impl FnOnce() -> Result<ArchiveCount>,
) -> Event {
    let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(count)) {
        Ok(Ok(count)) => Ok(count),
        Ok(Err(error)) => Err(format!("{error:#}")),
        Err(_) => Err("清点压缩包时后台操作意外退出".into()),
    };
    Event::ExtractCount(generation, result)
}

enum RuleText {
    Number(u64),
    InvalidNumber,
    Text,
}

fn classify_rule_text(spec: Option<&super::rules::RuleSpec>, value: &str) -> RuleText {
    let Some(spec) = spec.filter(|spec| spec.kind == "number") else {
        return RuleText::Text;
    };
    match parse_capacity(value, spec.unit.as_deref() == Some("bytes")) {
        Ok(value) => RuleText::Number(value),
        Err(()) => RuleText::InvalidNumber,
    }
}

/// 文本编辑保留非法草稿，合法数字用统一字节数回写可见行。
fn apply_rule_text(ui: &impl PumpView, state: &Rc<RefCell<State>>, key: &str, value: &str) {
    let Ok(specs) = super::rules::specs() else {
        return;
    };
    let spec = specs.iter().find(|s| s.key == key);
    let (parsed, numeric) = match classify_rule_text(spec, value) {
        RuleText::Number(number) => {
            state.borrow_mut().invalid_rule_inputs.remove(key);
            (serde_json::Value::from(number), true)
        }
        RuleText::InvalidNumber => {
            retain_invalid_number(ui, state, key, value);
            return;
        }
        RuleText::Text => (serde_json::Value::from(value), false),
    };
    if change_rule(ui, state, key, &parsed) {
        patch_rule_row(ui, key, |row| {
            row.value = match parsed.as_u64() {
                Some(number) => number.to_string().into(),
                None => value.into(),
            };
        });
        // 数值回到默认值后，关闭依赖的高级行可能不再显示。
        sync_rules(ui, &state.borrow());
    } else if numeric {
        retain_invalid_number(ui, state, key, value);
    }
}

/// 勾选和下拉必须更新原行，避免在列表回调里重建控件并丢掉刚选的值。
fn apply_rule_bool(ui: &impl PumpView, state: &Rc<RefCell<State>>, key: &str, value: bool) {
    if change_rule(ui, state, key, &value.into()) {
        patch_rule_row(ui, key, |row| row.checked = value);
        sync_rules(ui, &state.borrow());
    }
}

fn apply_rule_choice(ui: &impl PumpView, state: &Rc<RefCell<State>>, key: &str, index: i32) {
    let Ok(specs) = super::rules::specs() else {
        return;
    };
    let Some(spec) = specs.iter().find(|spec| spec.key == key) else {
        return;
    };
    let Some(choice) = spec.choices.get(usize::try_from(index.max(0)).unwrap_or(0)) else {
        return;
    };
    let value = serde_json::Value::from(choice[0].as_str());
    if change_rule(ui, state, key, &value) {
        patch_rule_row(ui, key, |row| {
            row.index = index;
            row.hint = hint_for(spec, &value).into();
        });
        sync_rules(ui, &state.borrow());
    }
}

fn change_rule(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    key: &str,
    value: &serde_json::Value,
) -> bool {
    let previous = {
        let state = state.borrow();
        if state.tool == Tool::Organizer {
            state.config.organizer_plan_json()
        } else {
            None
        }
    };
    if !changed(ui, state, key, value) {
        return false;
    }
    let mut state = state.borrow_mut();
    cancel_extract_count(&mut state);
    if previous.is_some() && previous != state.config.organizer_plan_json() {
        revoke_organizer_plan(ui, &mut state);
    }
    true
}

fn revoke_organizer_plan(ui: &impl PumpView, state: &mut State) {
    state.organizer_draft_revision = state.organizer_draft_revision.wrapping_add(1);
    state.plan_load.state.fetch_add(1, Ordering::AcqRel);
    ui.set_ready(false);
    ui.set_plan_editable(false);
}

/// 在交给写入线程前废止有交集的计划。只比较路径分量，不在界面线程访问文件系统。
pub(super) fn revoke_plan_for_write(ui: &impl PumpView, state: &mut State, output: &Path) {
    if state.task.is_none() || !super::ui_state::organizer_plan_matches_draft(state) {
        return;
    }
    fn key(path: &Path) -> Option<PathBuf> {
        let absolute = std::path::absolute(path).ok()?;
        if absolute.components().any(|part| part == std::path::Component::ParentDir) {
            return None;
        }
        let text = absolute.to_str()?;
        #[cfg(windows)]
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return Some(jchtools_file_core::fsutil::fold_rel(&format!(r"\\{unc}")).into());
        }
        #[cfg(windows)]
        let text = text.strip_prefix(r"\\?\").unwrap_or(text);
        Some(jchtools_file_core::fsutil::fold_rel(text).into())
    }
    // Windows 自动生成的 8.3 别名（如 REPORT~1）可能与长名指向同一目录。
    // 不查磁盘展开短名；仅当有其他可明确区分的分量时才保留计划。
    fn possible_alias(part: std::path::Component<'_>) -> bool {
        let std::path::Component::Normal(name) = part else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return true;
        };
        let stem = name.split('.').next().unwrap_or_default();
        stem.rsplit_once('~').is_some_and(|(_, suffix)| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
    }
    let directory = ui.get_organizer_directory_draft();
    if let (Some(root), Some(target)) = (key(Path::new(directory.as_str())), key(output)) {
        if root.components().zip(target.components()).any(|(a, b)| {
            a != b && !possible_alias(a) && !possible_alias(b)
        }) {
            return;
        }
    }
    revoke_organizer_plan(ui, state);
    tracing::info!(event = "organizer_plan_revoked", root = %directory, output = %output.display(),
        "写入范围与整理计划重叠或无法区分，须重新分析");
}

pub(super) fn revoke_organizer_on_directory_edit(ui: &impl PumpView, state: &mut State) {
    if state.tool == Tool::Organizer && ui.get_organizer_directory_draft() != ui.get_directory() {
        ui.set_organizer_directory_draft(ui.get_directory());
        revoke_organizer_plan(ui, state);
    }
}

fn set_advanced_rules(ui: &impl PumpView, state: &Rc<RefCell<State>>, show: bool) {
    state.borrow_mut().show_advanced = show;
    ui.set_show_advanced(show);
    refresh(ui, &state.borrow());
}

fn search_tool_rows(query: &str) -> Vec<ToolRow> {
    let query = query.to_lowercase();
    tools()
        .iter()
        .filter(|tool| {
            query.is_empty()
                || format!("{} {}", tool.name, tool.summary)
                    .to_lowercase()
                    .contains(&query)
        })
        .map(registry::row)
        .collect()
}

fn select_rule_section(state: &mut State, index: i32) -> Option<i32> {
    let index = index.max(0);
    let section = state.tool.sections().get(usize::try_from(index).ok()?)?;
    state.section = section.to_string();
    Some(index)
}

fn show_rule_section(ui: Option<&impl PumpView>, state: &Rc<RefCell<State>>, index: i32) {
    let selected = select_rule_section(&mut state.borrow_mut(), index);
    if let (Some(selected), Some(ui)) = (selected, ui) {
        ui.set_section(selected);
        refresh(ui, &state.borrow());
    }
}

fn edit_directory_state(state: &mut State, has_task: bool) -> Option<u64> {
    // 两种旧结果都失效：清点确认不能使用旧目录的数量，空闲目录检查也不能覆盖新输入。
    let previous = state.extract_generation;
    cancel_extract_count(state);
    if previous == state.extract_generation {
        state.extract_generation += 1;
    }
    let generation = invalidate_idle_directory(state);
    (has_task && state.tool == Tool::Organizer).then_some(generation)
}

fn directory_edited(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
) -> Option<u64> {
    // 去抖期间不得凭陈旧的 ready 打开确认框。
    ui.set_ready(false);
    if ui.get_confirm_kind() == 1 {
        ui.set_confirm_kind(0);
        ui.set_confirm_pending(false);
    }
    let debounce_plan = {
        let mut state = state.borrow_mut();
        revoke_organizer_on_directory_edit(ui, &mut state);
        edit_directory_state(&mut state, ui.get_has_task())
    };
    if debounce_plan.is_none() {
        sync_ready_after_directory(ui, &state.borrow(), out);
    }
    debounce_plan
}

fn revalidate_edited_directory(
    ui: &impl PumpView,
    state: &State,
    out: &EventSender,
    generation: u64,
) {
    // 切工具或更新规则已经使旧目录请求过期；不能再禁用新快照刚点亮的执行按钮。
    if state.idle_directory_generation.get() == generation {
        sync_ready_after_directory(ui, state, out);
    }
}

fn apply_navigation(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
    page: PageKey,
    page_changed: impl FnOnce(),
) {
    // 外部唤起也经过此入口；确认结果依赖原页面，不能绕过模态框切页。
    let kind = ui.get_confirm_kind();
    if kind != 0 {
        tracing::info!(
            component = "gui", event = "navigation_blocked_by_confirmation",
            target_page = ?page, confirm_kind = kind, "保留当前页面，等待用户处理确认框"
        );
        return;
    }
    if let Some(tool) = registry::page_tool(page) {
        apply_tool_switch(ui, state, out, tool, page_changed);
        return;
    }
    let title = match page {
        PageKey::Settings => "设置",
        PageKey::About => "关于",
        _ => return,
    };
    ui.set_active_page_title(title.into());
    ui.set_active_page(page);
    ui.set_error_text("".into());
    ui.set_notice_text("".into());
    page_changed();
}

fn next_page(page: usize, direction: i32) -> usize {
    if direction < 0 {
        page.saturating_sub(1)
    } else {
        page + 1
    }
}

fn next_fail_page(state: &State, direction: i32) -> Option<usize> {
    let next = next_page(state.fail_page, direction);
    (state.extract_task.is_some() && next < state.fail_page_starts.len()).then_some(next)
}

fn organizer_confirmation(directory: &str, summary: &str, config: &Config) -> String {
    format!(
        "目标目录：{directory}\n只执行「整理计划」中已勾选的文件和项目操作，并清理实际空目录。原计划包含已取消勾选的项目。\n{summary}\n\n处理规则\n{}{}",
        config.destructive_warning(),
        super::ui_state::scope_notice_for(config, Tool::Organizer).map_or_else(String::new, |scope| format!("\n{scope}"))
    )
}

fn request_apply(ui: &impl PumpView, state: &State) {
    if state.close_after || !ui.get_ready() || !super::ui_state::organizer_plan_matches_draft(state) {
        return;
    }
    ui.set_confirm_text(
        organizer_confirmation(
            ui.get_directory().as_str(),
            ui.get_summary().as_str(),
            &state.config,
        )
        .into(),
    );
    ui.set_acknowledge(false);
    ui.set_confirm_kind(2);
}

enum SyncAction {
    SettingsPage,
    ConverterSelection,
    Analyze,
    Count(ExtractCountRequest),
    FailPage(usize),
    DebounceDirectory(u64),
}

/// 同步控制器发出需要异步处理的请求；原生定时器与后台服务在这里消费请求。
pub(super) fn wire_sync(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    let debounce = slint::Timer::default();
    let worker_out = out.clone();
    wire_sync_with(ui, state, out, move |ui, state, action| {
        match action {
            SyncAction::SettingsPage => super::settings::page_changed(ui, state, &worker_out),
            SyncAction::ConverterSelection => start_markdown_readiness(ui, state, &worker_out),
            // 分析阶段只读，不需要破坏性确认。
            SyncAction::Analyze => start_task(
                ui,
                state,
                super::exit_paused() || super::exit_stopping(),
                false,
                |task| task.spawn(&worker_out),
            ),
            SyncAction::Count(request) => {
                let out = worker_out.clone();
                let progress_out = out.clone();
                // 清点引擎统一执行原路径链接检查、规范化和范围校验。
                drop(spawn_extract_count(
                    request,
                    |directory, config, cancel, progress| {
                        extract_engine::count_archives_reporting(directory, config, cancel, progress)
                    },
                    move |event| {
                        let _ = progress_out.send(event);
                    },
                    move |event| {
                        let _ = out.send(event);
                    },
                ));
            }
            SyncAction::FailPage(page) => request_fail_page(state, page),
            SyncAction::DebounceDirectory(generation) => {
                let weak = ui.as_weak();
                let state = state.clone();
                let out = worker_out.clone();
                debounce.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(300),
                    move || {
                        if let Some(ui) = weak.upgrade() {
                            revalidate_edited_directory(&ui, &state.borrow(), &out, generation);
                        }
                    },
                );
            }
        }
    });
}

fn wire_sync_with(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
    dispatch: impl Fn(&AppWindow, &Rc<RefCell<State>>, SyncAction) + 'static,
) {
    let dispatch = Rc::new(dispatch);
    ui.set_app_version(jchtools_foundation::APP_VERSION.into());
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let out = out.clone();
        let dispatch = dispatch.clone();
        ui.on_root_edited(move || {
            if let Some(ui) = weak.upgrade() {
                if let Some(generation) = directory_edited(&ui, &state, &out) {
                    dispatch(&ui, &state, SyncAction::DebounceDirectory(generation));
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let dispatch = dispatch.clone();
        ui.on_convert_selection_changed(move || {
            if let Some(ui) = weak.upgrade() {
                dispatch(&ui, &state, SyncAction::ConverterSelection);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_search_tools(move |query| {
            if let Some(ui) = weak.upgrade() {
                let tools = search_tool_rows(query.as_str());
                ui.set_tools(Rc::new(VecModel::from(tools)).into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let dispatch = dispatch.clone();
        let out = out.clone();
        ui.on_navigation(move |page| {
            if let Some(ui) = weak.upgrade().filter(|ui| !ui.get_close_draining()) {
                apply_navigation(
                    &ui,
                    &state,
                    &out,
                    page,
                    || dispatch(&ui, &state, SyncAction::SettingsPage),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_select_section(move |index| {
            show_rule_section(weak.upgrade().as_ref(), &state, index);
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_rule_bool(move |key, value| {
            if let Some(ui) = weak.upgrade() {
                apply_rule_bool(&ui, &state, key.as_str(), value);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_rule_choice(move |key, index| {
            if let Some(ui) = weak.upgrade() {
                apply_rule_choice(&ui, &state, key.as_str(), index);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_toggle_advanced(move |show| {
            if let Some(ui) = weak.upgrade() {
                set_advanced_rules(&ui, &state, show);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_rule_text(move |key, value| {
            if let Some(ui) = weak.upgrade() {
                apply_rule_text(&ui, &state, key.as_str(), value.as_str());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let dispatch = dispatch.clone();
        ui.on_request_start(move || {
            if let Some(ui) = weak.upgrade() {
                dispatch(&ui, &state, SyncAction::Analyze);
            }
        });
    }
    {
        // X-02：解压是一段确认。先弹确认框（数量先占位），后台清点压缩包后原位更新文案。
        let weak = ui.as_weak();
        let state = state.clone();
        let dispatch = dispatch.clone();
        ui.on_request_extract_start(move || {
            if let Some(ui) = weak.upgrade().filter(|ui| !ui.get_close_draining()) {
                begin_extract_count(&ui, &state, |request| {
                    dispatch(&ui, &state, SyncAction::Count(request))
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_request_apply(move || {
            if let Some(ui) = weak.upgrade() {
                request_apply(&ui, &state.borrow());
            }
        });
    }
    {
        // U-10：失败列表翻页。页游标存在才发起（翻页按钮只在对应页真实存在时启用）；
        // 采用「先加载、结果落地再提交页码」，失败时按钮保持与列表一致。
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_fail_page(move |direction| {
            let next = next_fail_page(&state.borrow(), direction);
            if let (Some(page), Some(ui)) = (next, weak.upgrade()) {
                dispatch(&ui, &state, SyncAction::FailPage(page));
            }
        });
    }
}

type CloseApproval = RefCell<Vec<(usize, &'static str)>>;

enum WindowClose {
    WaitForSave,
    Confirm(Vec<(usize, &'static str)>),
    Idle,
}

fn close_observers() -> Observers {
    #[cfg(windows)]
    { super::app_exit::observers() }
    #[cfg(not(windows))]
    { Observers::default() }
}

fn window_close(ui: &AppWindow, state: &State) -> WindowClose {
    let mut pending = Vec::new();
    for job in jobs::capture(Some(ui), state, close_observers()) {
        if job.holds_window_confirmation() {
            return WindowClose::WaitForSave;
        }
        if job.affects(Scope::Window) {
            pending.push(job.confirmation_key());
        }
    }
    if pending.is_empty() { WindowClose::Idle } else { WindowClose::Confirm(pending) }
}

fn show_file_server_pending(ui: &AppWindow) {
    ui.set_notice_text("文件服务器正在提交发布配置；请等待本次结果，再关闭窗口。".into());
}

pub(super) fn stop_window_job(ui: Option<&AppWindow>, state: &RefCell<State>, job: Callback) {
    match job {
        Callback::ExtractCount => cancel_extract_count(&mut state.borrow_mut()),
        Callback::Trial => { state.borrow().codeagent_sharing.stop_trial(); }
        Callback::Meeting | Callback::Clipboard => {
            #[cfg(windows)]
            super::app_exit::stop_observer(job);
        }
        Callback::ProxyTest => {
            #[cfg(windows)]
            if let Some(ui) = ui {
                super::proxy_management::stop_for_exit(ui);
            }
        }
        Callback::VisualTransfer => {
            #[cfg(windows)]
            if let Some(ui) = ui {
                ui.invoke_visual_transfer_stop();
            }
        }
        Callback::Migration => unreachable!("普通关窗不停止启动迁移"),
    }
}

fn stop_for_window_close(ui: Option<&AppWindow>, state: &RefCell<State>) {
    jobs::request_stop(ui, state, close_observers(), Scope::Window, |job| {
        stop_window_job(ui, state, job);
    });
}

/// 确认后先执行控制器门禁和状态变更，仅将运行请求交给宿主。
fn handle_confirmed(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    host: &impl LifecycleHost,
    close_approval: &CloseApproval,
    kind: i32,
) {
    match kind {
        -4 => {
            super::md_git::decline_md_override(ui, state);
            return;
        }
        -1 => {
            cancel_extract_count(&mut state.borrow_mut());
            return;
        }
        _ => {}
    }
    if host.paused() || state.borrow().close_after {
        return;
    }
    match kind {
        3 if ui.get_close_confirming() => {
            let approved = close_approval.take();
            let wait = match window_close(ui, &state.borrow()) {
                WindowClose::WaitForSave => {
                    show_file_server_pending(ui);
                    return;
                }
                WindowClose::Confirm(pending) => {
                    if pending.iter().any(|job| !approved.contains(job)) {
                        ui.set_notice_text("确认期间出现新的任务；未停止任何任务，请重新关闭窗口。".into());
                        return;
                    }
                    true
                }
                WindowClose::Idle => false,
            };
            if wait {
                ui.set_status("取消任务中，完成当前安全操作后关闭".into());
                #[cfg(windows)]
                if super::app_exit::start_window_close(ui) {
                    return;
                }
                state.borrow_mut().close_after = true;
                ui.set_close_draining(true);
            }
            stop_for_window_close(Some(ui), state);
            if !wait {
                host.exit_loop();
            }
        }
        4 => host.submit_md_override(ui, state),
        2 => start_task(ui, state, host.paused(), true, |job| {
            host.submit_file_task(job)
        }),
        // 未清点、未勾选、确认框已关闭时都不能启动。
        1 if ui.get_active_page() == PageKey::Extract
            && ui.get_confirm_kind() == 1
            && !ui.get_confirm_pending()
            && ui.get_acknowledge() =>
        {
            start_extract(ui, state, host.paused(), |job| host.submit_file_task(job));
        }
        _ => {}
    }
}

/// 窗口关闭收尾（自 on_close_requested 抽出）：有活动时转确认框（kind=3）等待用户
/// 确认，否则请求全部可取消阶段停止并退出事件循环。upgrade 失败（窗口已销毁）时
/// 保持原语义：跳过守卫，仍取消共享任务并退出。
fn handle_window_close(
    ui: Option<&AppWindow>,
    state: &RefCell<State>,
    paused_for_exit: bool,
    close_approval: &CloseApproval,
    exit_loop: impl FnOnce(),
) -> slint::CloseRequestResponse {
    if let Some(ui) = ui {
        if paused_for_exit || ui.get_close_confirming() || state.borrow().close_after {
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        match window_close(ui, &state.borrow()) {
            WindowClose::WaitForSave => {
                show_file_server_pending(ui);
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            WindowClose::Confirm(pending) => {
                let mut labels = Vec::new();
                for &(_, label) in &pending {
                    jobs::push_label(&mut labels, label);
                }
                ui.set_close_confirm_text(format!("正在进行：{}。\n\n确认后会请求取消可停止的任务，并等待已提交的保存和当前安全操作结束，再关闭窗口。已完成的操作不会自动回滚；独立后台服务不受影响。", labels.join("、")).into());
                close_approval.replace(pending);
                ui.set_close_confirming(true);
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            WindowClose::Idle => {}
        }
    }
    stop_for_window_close(ui, state);
    exit_loop();
    slint::CloseRequestResponse::HideWindow
}


fn toggle_pause(state: &State) -> Option<bool> {
    // Git 和转换不接入暂停检查点，不得冻结展示。
    if matches!(
        state.runtime,
        RuntimeMode::Git | RuntimeMode::MarkdownConverter
    ) {
        return None;
    }
    let control = state.control.as_ref()?;
    let pause = !control.is_paused();
    control.pause(pause);
    Some(pause)
}

fn pause_task(ui: &impl PumpView, state: &State) {
    let Some(paused) = toggle_pause(state) else {
        ui.set_status("当前工具的任务不支持暂停".into());
        return;
    };
    ui.set_paused(paused);
    ui.set_status(
        if paused {
            "已请求暂停；正在运行的压缩包在完成后暂停，Hash 和整理操作在分块/文件边界暂停"
        } else {
            "继续处理"
        }
        .into(),
    );
}

fn cancel_task(ui: &impl PumpView, state: &State, global: bool) {
    if !ui.get_busy()
        || (!global && ui.get_active_page() != registry::page_key(runtime_tool(state.runtime)))
    {
        return;
    }
    let accepted = jobs::runtime(Some(ui), Some(state))
        .is_some_and(|job| matches!(job.phase, Phase::Cancelable(cancel) if cancel.signal()));
    if accepted {
        ui.set_status("正在取消；当前操作完成后停止，不会继续后续操作".into());
    }
}

fn selection_failed(task: PathBuf) -> Event {
    Event::SelectionSaved(task, None, Some("保存勾选时后台操作意外退出".into()))
}

fn save_plan_selection(task: PathBuf, id: i64, selected: bool) -> Event {
    match std::panic::catch_unwind(|| {
        Database::open_existing(&task).and_then(|db| db.set_selected(id, selected))
    }) {
        Ok(Ok(())) => Event::SelectionSaved(task, Some((id, selected)), None),
        Ok(Err(error)) => Event::SelectionSaved(task, None, Some(format!("{error:#}"))),
        Err(_) => selection_failed(task),
    }
}

fn save_queued_selections(
    queue: mpsc::Receiver<(PathBuf, i64, bool)>,
    mut publish: impl FnMut(Event),
) {
    // 同一写端按用户操作顺序落库，失败项也要回包且不能丢掉后续勾选。
    for (task, id, selected) in queue {
        publish(save_plan_selection(task, id, selected));
    }
}

fn queue_plan_selection(
    state: &RefCell<State>,
    writer: &mpsc::Sender<(PathBuf, i64, bool)>,
    id: &str,
    selected: bool,
    window_busy: Option<bool>,
    update_view: impl FnOnce(i64),
) -> Option<Event> {
    let task = state.borrow().task.clone()?;
    let id = id.parse::<i64>().ok()?;
    if window_busy.is_some_and(|busy| {
        let state = state.borrow();
        busy || state.close_after || state.plan_recompute_inflight != 0
    }) {
        return None;
    }
    update_view(id);
    {
        let mut state = state.borrow_mut();
        // 每次勾选作废旧页面和快照，避免更早的选择覆盖新值。
        state.plan_load.page.fetch_add(1, Ordering::AcqRel);
        state.plan_load.state.fetch_add(1, Ordering::AcqRel);
        state.plan_page_pending = true;
        state.pending_selection += 1;
    }
    writer.send((task, id, selected)).err().map(|error| {
        let (task, _, _) = error.0;
        selection_failed(task)
    })
}

fn toggle_plan_selection(
    ui: Option<&impl PumpView>,
    state: &RefCell<State>,
    writer: &mpsc::Sender<(PathBuf, i64, bool)>,
    id: &str,
    selected: bool,
) -> Option<Event> {
    if ui.is_some_and(|ui| !ui.get_plan_editable()) {
        return None;
    }
    queue_plan_selection(
        state,
        writer,
        id,
        selected,
        ui.map(PumpView::get_busy),
        |id| {
            if let Some(ui) = ui {
                // 在途勾选禁止执行，行状态立即更新；失败后按数据库真值恢复。
                ui.set_ready(false);
                patch_plan_row(ui, id, selected);
            }
        },
    )
}

fn turn_plan_page(state: &mut State, direction: i32) -> Option<(PathBuf, PlanQuery)> {
    let next = next_page(state.page, direction);
    let start = *state.page_starts.get(next)?;
    let task = state.task.clone()?;
    // 新请求可以顶替重算后尚未显示的页，届时也必须取回摘要。
    let with_summary = std::mem::replace(&mut state.plan_page_pending, true);
    // 等成功事件才提交页码，失败时维持旧列表和按钮状态。
    Some((
        task,
        PlanQuery::page(start, next, state.plan_filter.clone(), with_summary),
    ))
}

fn filter_plan_page(state: &mut State, kind: &str) -> Option<(PathBuf, PlanQuery)> {
    let task = state.task.clone()?;
    // 筛选随胶囊立即切换，旧页游标不再有效。
    state.plan_filter = (!kind.is_empty()).then(|| kind.to_string());
    state.page = 0;
    state.page_starts = vec![0];
    let with_summary = std::mem::replace(&mut state.plan_page_pending, true);
    Some((
        task,
        PlanQuery::page(0, 0, state.plan_filter.clone(), with_summary),
    ))
}

fn request_plan_page(
    ui: &impl PumpView,
    state: &mut State,
    direction: i32,
    load: impl FnOnce(&Arc<PlanLoadSync>, PathBuf, String, PlanQuery),
) {
    let directory = ui.get_directory().to_string();
    if let Some((task, query)) = turn_plan_page(state, direction) {
        ui.set_ready(false);
        ui.set_plan_editable(false);
        load(&state.plan_load, task, directory, query);
    }
}

fn request_plan_filter(
    ui: &impl PumpView,
    state: &mut State,
    kind: &str,
    load: impl FnOnce(&Arc<PlanLoadSync>, PathBuf, String, PlanQuery),
) {
    let directory = ui.get_directory().to_string();
    let Some((task, query)) = filter_plan_page(state, kind) else {
        return;
    };
    ui.set_ready(false);
    ui.set_plan_editable(false);
    ui.set_plan_prev_enabled(false);
    ui.set_plan_next_enabled(false);
    ui.set_plan_page_label("加载中…".into());
    load(&state.plan_load, task, directory, query);
}

fn open_report(
    state: &RefCell<State>,
    open: impl FnOnce(&Path) -> std::io::Result<()>,
    show_failure: impl FnOnce(std::io::Error),
) {
    let state = state.borrow();
    let Some(path) = &state.task else { return };
    let request_id = jchtools_foundation::logging::new_operation_id();
    tracing::info!(component = "gui", event = "report_open_started", operation_id = %request_id, request_id = %request_id, attempt = 1, path = %path.display(), "请求打开报告目录");
    match open(path) {
        Ok(()) => {
            tracing::info!(component = "gui", event = "report_open_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, "报告目录打开请求已提交")
        }
        Err(error) => {
            tracing::error!(component = "gui", event = "report_open_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, error_type = ?error.kind(), error_code = ?error.raw_os_error(), "报告目录打开失败");
            show_failure(error);
        }
    }
}

trait DragWindow {
    fn maximized(&self) -> bool;
    fn scale(&self) -> f64;
    fn origin(&self) -> (f64, f64);
    fn restore(&self);
    fn move_to(&self, position: slint::PhysicalPosition);
}

impl DragWindow for slint::Window {
    fn scale(&self) -> f64 {
        f64::from(self.scale_factor())
    }

    fn maximized(&self) -> bool {
        self.is_maximized()
    }

    fn origin(&self) -> (f64, f64) {
        let position = self.position();
        (f64::from(position.x), f64::from(position.y))
    }

    fn restore(&self) {
        self.set_maximized(false);
    }

    fn move_to(&self, position: slint::PhysicalPosition) {
        self.set_position(position);
    }
}

// 光标查询失败时，把标题栏局部逻辑坐标换算成屏幕物理坐标；每次以实际窗口位置为准。
fn local_to_screen(origin: (f64, f64), local: (f64, f64), scale: f64) -> (f64, f64) {
    (origin.0 + local.0 * scale, origin.1 + local.1 * scale)
}

fn start_window_drag(
    window: &impl DragWindow,
    point: impl FnOnce() -> Option<(f64, f64)>,
    fallback: (f64, f64),
) -> WindowDrag {
    // 仅记录按下点；最大化窗口须等真正移动才还原，不能打断双击切换。
    let restoring = window.maximized();
    let origin = window.origin();
    WindowDrag {
        origin,
        press: point().unwrap_or_else(|| local_to_screen(origin, fallback, window.scale())),
        restoring,
    }
}

fn move_window_drag(
    window: &impl DragWindow,
    drag: Option<&mut WindowDrag>,
    point: impl FnOnce() -> Option<(f64, f64)>,
    fallback: (f64, f64),
) {
    let Some(drag) = drag else { return };
    let pointer =
        point().unwrap_or_else(|| local_to_screen(window.origin(), fallback, window.scale()));
    match update_drag(drag, pointer, || window.maximized(), || window.origin()) {
        DragUpdate::Restore => window.restore(),
        DragUpdate::Reanchored => (),
        DragUpdate::Move(position) => window.move_to(position),
    }
}

enum DragUpdate {
    Restore,
    Reanchored,
    Move(slint::PhysicalPosition),
}

fn update_drag(
    drag: &mut WindowDrag,
    pointer: (f64, f64),
    is_maximized: impl FnOnce() -> bool,
    restored_position: impl FnOnce() -> (f64, f64),
) -> DragUpdate {
    if drag.restoring {
        // 还原后再锚定，不能沿用最大化时的坐标。
        if is_maximized() {
            return DragUpdate::Restore;
        }
        drag.origin = restored_position();
        drag.press = pointer;
        drag.restoring = false;
        return DragUpdate::Reanchored;
    }
    // 坐标仅用于显示：舍入到像素并夹到 i32 的有效范围。
    #[allow(clippy::cast_possible_truncation)]
    let pixel = |position: f64| {
        position
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
            .round() as i32
    };
    DragUpdate::Move(slint::PhysicalPosition::new(
        pixel(drag.origin.0 + pointer.0 - drag.press.0),
        pixel(drag.origin.1 + pointer.1 - drag.press.1),
    ))
}

trait LifecycleHost {
    fn paused(&self) -> bool;
    fn submit_file_task(&self, task: FileTaskLaunch);
    fn submit_md_override(&self, ui: &AppWindow, state: &Rc<RefCell<State>>);
    fn exit_loop(&self);
    fn load(
        &self,
        ui: &AppWindow,
        plan: &Arc<PlanLoadSync>,
        task: PathBuf,
        directory: String,
        query: PlanQuery,
    );
    fn open(&self, path: &Path) -> std::io::Result<()>;
    fn notify(&self, event: Event);
}

struct NativeLifecycle(EventSender);

impl LifecycleHost for NativeLifecycle {
    fn paused(&self) -> bool {
        super::exit_paused() || super::exit_stopping()
    }

    fn submit_file_task(&self, task: FileTaskLaunch) {
        task.spawn(&self.0);
    }

    fn submit_md_override(&self, ui: &AppWindow, state: &Rc<RefCell<State>>) {
        confirm_md_override(ui, state, &self.0);
    }

    fn exit_loop(&self) {
        let _ = slint::quit_event_loop();
    }

    fn load(
        &self,
        ui: &AppWindow,
        plan: &Arc<PlanLoadSync>,
        task: PathBuf,
        directory: String,
        query: PlanQuery,
    ) {
        ui.load_plan(&self.0, plan, task, directory, query);
    }

    fn open(&self, path: &Path) -> std::io::Result<()> {
        open::that(path)
    }

    fn notify(&self, event: Event) {
        let _ = self.0.send(event);
    }
}

/// 任务生命周期与窗口控制回调（确认、暂停、取消、勾选、计划翻页/筛选、
/// 打开任务目录、自绘标题栏拖动、关窗确认）。
pub(super) fn wire_task_lifecycle(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    let (selection_writer, selection_queue) = mpsc::channel::<(PathBuf, i64, bool)>();
    let selection_out = out.clone();
    std::thread::spawn(move || {
        save_queued_selections(selection_queue, |event| {
            let _ = selection_out.send(event);
        });
    });
    wire_task_lifecycle_with(ui, state, selection_writer, NativeLifecycle(out.clone()));
}

fn wire_task_lifecycle_with(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    selection_writer: mpsc::Sender<(PathBuf, i64, bool)>,
    host: impl LifecycleHost + 'static,
) -> Rc<CloseApproval> {
    let host = Rc::new(host);
    let close_approval = Rc::new(CloseApproval::default());
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let host = host.clone();
        let close_approval = close_approval.clone();
        ui.on_confirmed(move |kind| {
            if let Some(ui) = weak.upgrade() {
                handle_confirmed(&ui, &state, host.as_ref(), &close_approval, kind);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_pause_task(move || {
            if let Some(ui) = weak.upgrade() {
                pause_task(&ui, &state.borrow());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_cancel_task(move || {
            if let Some(ui) = weak.upgrade() {
                cancel_task(&ui, &state.borrow(), false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_cancel_running_task(move || {
            if let Some(ui) = weak.upgrade() {
                cancel_task(&ui, &state.borrow(), true);
            }
        });
    }
    {
        let state = state.clone();
        let host = host.clone();
        let weak = ui.as_weak();
        ui.on_plan_toggle(move |id, selected| {
            let failed = toggle_plan_selection(
                weak.upgrade().as_ref(),
                &state,
                &selection_writer,
                id.as_str(),
                selected,
            );
            if let Some(event) = failed {
                host.notify(event);
            }
        });
    }
    {
        let state = state.clone();
        let host = host.clone();
        let weak = ui.as_weak();
        ui.on_plan_page(move |direction| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            request_plan_page(
                &ui,
                &mut state.borrow_mut(),
                direction,
                |plan, task, directory, query| {
                    host.load(&ui, plan, task, directory, query);
                },
            );
        });
    }
    {
        // 计划类型筛选：""=全部，否则 snake_case kind
        let state = state.clone();
        let host = host.clone();
        let weak = ui.as_weak();
        ui.on_filter_plan(move |kind| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            request_plan_filter(
                &ui,
                &mut state.borrow_mut(),
                kind.as_str(),
                |plan, task, directory, query| {
                    host.load(&ui, plan, task, directory, query);
                },
            );
        });
    }
    {
        let state = state.clone();
        let weak = ui.as_weak();
        let host = host.clone();
        ui.on_open_report(move || {
            open_report(
                &state,
                |path| host.open(path),
                |error| {
                    if let Some(ui) = weak.upgrade() {
                        show_error(&ui, error);
                    }
                },
            );
        });
    }
    {
        let weak = ui.as_weak();
        let drag = Rc::new(RefCell::new(None::<WindowDrag>));
        let anchor = drag.clone();
        ui.on_window_drag_start(move |x, y| {
            if let Some(ui) = weak.upgrade() {
                *anchor.borrow_mut() = Some(start_window_drag(
                    ui.window(),
                    pointer_position,
                    (f64::from(x), f64::from(y)),
                ));
            }
        });
        let weak = ui.as_weak();
        ui.on_window_drag_move(move |x, y| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            move_window_drag(
                ui.window(),
                drag.borrow_mut().as_mut(),
                pointer_position,
                (f64::from(x), f64::from(y)),
            );
        });
    }
    {
        let state = state.clone();
        let weak = ui.as_weak();
        let close_approval = close_approval.clone();
        ui.window().on_close_requested(move || {
            handle_window_close(weak.upgrade().as_ref(), &state, host.paused(), &close_approval, || {
                host.exit_loop()
            })
        });
    }
    close_approval
}

#[cfg(test)]
mod tests {
    use super::super::{
        control, model_fixture::model, run::initial_state, ui_pump::MemoryView, Control, PlanRow,
    };
    use super::*;
    use jchtools_file_core::{
        config::DeleteMode,
        model::{Action, ActionKind},
    };
    use slint::Model;
    use std::cell::Cell;

    fn sync_model(
        state: &Rc<RefCell<State>>,
        dispatch: impl Fn(SyncAction) + 'static,
    ) -> AppWindow {
        let ui = model();
        let (sender, _) = control::event_channel();
        wire_sync_with(
            &ui,
            state,
            &EventSender::new(sender),
            move |_, _, action| dispatch(action),
        );
        ui
    }

    fn rule_model(state: &Rc<RefCell<State>>) -> AppWindow {
        sync_model(state, |_| panic!("规则编辑用例没有后台服务"))
    }

    #[derive(Clone, Default)]
    struct MemoryLifecycle(Rc<LifecycleEffects>);

    #[derive(Default)]
    struct LifecycleEffects {
        file_tasks: RefCell<Vec<FileTaskLaunch>>,
        exits: Cell<usize>,
        pages: RefCell<Vec<(PathBuf, String, PlanQuery)>>,
        reports: RefCell<Vec<PathBuf>>,
        report_error: Cell<bool>,
        results: RefCell<Vec<Event>>,
        paused: Cell<bool>,
    }

    impl LifecycleHost for MemoryLifecycle {
        fn paused(&self) -> bool {
            self.0.paused.get()
        }

        fn submit_file_task(&self, task: FileTaskLaunch) {
            self.0.file_tasks.borrow_mut().push(task);
        }

        fn submit_md_override(&self, _: &AppWindow, _: &Rc<RefCell<State>>) {
            panic!("文件任务不得启动 Markdown 覆盖重跑");
        }

        fn load(
            &self,
            _: &AppWindow,
            _: &Arc<PlanLoadSync>,
            task: PathBuf,
            directory: String,
            query: PlanQuery,
        ) {
            self.0.pages.borrow_mut().push((task, directory, query));
        }

        fn open(&self, path: &Path) -> std::io::Result<()> {
            self.0.reports.borrow_mut().push(path.into());
            if self.0.report_error.get() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "拒绝访问报告目录",
                ));
            }
            Ok(())
        }

        fn notify(&self, event: Event) {
            self.0.results.borrow_mut().push(event);
        }

        fn exit_loop(&self) {
            self.0.exits.set(self.0.exits.get() + 1);
        }
    }

    fn lifecycle_model(
        state: &Rc<RefCell<State>>,
        effects: &MemoryLifecycle,
    ) -> (AppWindow, mpsc::Receiver<(PathBuf, i64, bool)>) {
        let (ui, pending, _) = lifecycle_model_with_close(state, effects);
        (ui, pending)
    }

    fn lifecycle_model_with_close(
        state: &Rc<RefCell<State>>,
        effects: &MemoryLifecycle,
    ) -> (AppWindow, mpsc::Receiver<(PathBuf, i64, bool)>, Rc<CloseApproval>) {
        let ui = model();
        let (writer, pending) = mpsc::channel();
        let approval = wire_task_lifecycle_with(&ui, state, writer, effects.clone());
        (ui, pending, approval)
    }

    #[test]
    fn conversion_feedback_survives_navigation_without_showing_on_another_page() {
        let state = Rc::new(RefCell::new(initial_state()));
        {
            let mut state = state.borrow_mut();
            state.tool = Tool::MarkdownConverter;
            state.runtime = RuntimeMode::MarkdownConverter;
            state.logs.push_back("旧工具正在收尾".into());
            state.convert_logs.push_back("文件转换完成".into());
        }
        let ui = sync_model(&state, |action| {
            assert!(matches!(action, SyncAction::SettingsPage));
        });
        ui.set_busy(true);
        ui.set_panel(2);
        ui.set_md_subpage(1);
        ui.set_convert_progress(0.5);
        ui.set_convert_progress_note("1 / 2".into());
        ui.set_error_text("先前错误".into());
        ui.set_notice_text("先前提示".into());
        ui.set_convert_detail_open(true);
        ui.set_convert_detail_text("可选组件缺失".into());
        ui.set_tool_search("Git".into());
        ui.invoke_search_tools("Git".into());
        assert!(!ui
            .get_tools()
            .iter()
            .any(|row| row.page == PageKey::Extract));
        ui.invoke_navigation(PageKey::Md);
        assert_eq!(ui.get_active_page(), PageKey::Md);
        assert_eq!(ui.get_panel(), 0);
        assert_eq!(ui.get_md_subpage(), 0);
        assert!(!ui.get_convert_detail_open());
        assert_eq!(ui.get_convert_detail_text(), "可选组件缺失");
        assert!(ui.get_error_text().is_empty() && ui.get_notice_text().is_empty());
        assert!(ui.get_tool_search().is_empty());
        assert!(ui
            .get_tools()
            .iter()
            .any(|row| row.page == PageKey::Extract));
        assert_eq!(state.borrow().logs.front().unwrap(), "旧工具正在收尾");
        ui.invoke_navigation(PageKey::MarkdownConverter);
        assert_eq!(ui.get_convert_progress_note().as_str(), "1 / 2");
        assert_eq!(ui.get_convert_log_text().as_str(), "文件转换完成");

        ui.set_busy(false);
        ui.set_codeagent_error("未确认本次同步结果".into());
        ui.invoke_navigation(PageKey::CodeAgent);
        assert_eq!(ui.get_active_page(), PageKey::CodeAgent);
        assert_eq!(ui.get_codeagent_error().as_str(), "未确认本次同步结果");
        assert!(ui.get_log_text().is_empty());
        assert_eq!(ui.get_convert_progress_note(), "1 / 2");
        assert_eq!(ui.get_metrics().as_str(), "尚未开始");
    }

    #[test]
    fn every_sidebar_row_opens_its_tool_and_system_pages_do_not_select_one() {
        let ui = MemoryView::default();
        let state = Rc::new(RefCell::new(initial_state()));
        let (sender, _receiver) = control::event_channel();
        let out = EventSender::new(sender);
        let choose = |page| apply_navigation(&ui, &state, &out, page, || {});
        let expected = [
            (PageKey::Extract, Tool::Extract),
            (PageKey::Organizer, Tool::Organizer),
            #[cfg(windows)]
            (PageKey::FileServer, Tool::FileServer),
            (PageKey::Md, Tool::Md),
            (PageKey::MarkdownConverter, Tool::MarkdownConverter),
            (PageKey::SnapOcr, Tool::SnapOcr),
            (PageKey::Git, Tool::Git),
            (PageKey::CrossClipboard, Tool::CrossClipboard),
            #[cfg(windows)]
            (PageKey::VisualTransfer, Tool::VisualTransfer),
            #[cfg(windows)]
            (PageKey::RedZoneClipboard, Tool::RedZoneClipboard),
            (PageKey::CodeAgent, Tool::CodeAgent),
            (PageKey::ScheduledTasks, Tool::ScheduledTasks),
            (PageKey::SystemPressure, Tool::SystemPressure),
            (PageKey::WeLinkForwarding, Tool::WeLinkForwarding),
            (PageKey::Meeting, Tool::Meeting),
            #[cfg(windows)]
            (PageKey::ProxyManagement, Tool::ProxyManagement),
        ];
        let rows = search_tool_rows("");
        assert_eq!(rows.len(), expected.len());
        for (row, (page, tool)) in rows.into_iter().zip(expected) {
            choose(row.page);
            assert_eq!(ui.get_active_page(), page);
            assert_eq!(*ui.active_page_title.borrow(), row.name);
            assert_eq!(state.borrow().tool, tool);
        }
        let last_tool = state.borrow().tool;
        choose(PageKey::Settings);
        assert_eq!(ui.get_active_page(), PageKey::Settings);
        assert_eq!(*ui.active_page_title.borrow(), "设置");
        assert_eq!(state.borrow().tool, last_tool);
    }

    #[test]
    fn settings_activation_keeps_counting_and_completed_confirmations_on_extract() {
        let ui = MemoryView::default();
        let state = Rc::new(RefCell::new(initial_state()));
        let (sender, _receiver) = control::event_channel();
        let out = EventSender::new(sender);
        apply_navigation(&ui, &state, &out, PageKey::Extract, || {});
        ui.set_confirm_kind(1);
        for pending in [true, false] {
            ui.set_confirm_pending(pending);
            apply_navigation(&ui, &state, &out, PageKey::Settings, || {});
            assert_eq!(ui.get_active_page(), PageKey::Extract);
            assert_eq!(ui.get_confirm_kind(), 1);
            assert_eq!(*ui.confirm_pending.borrow(), pending);
        }
        ui.set_confirm_kind(0);
        apply_navigation(&ui, &state, &out, PageKey::Settings, || {});
        assert_eq!(ui.get_active_page(), PageKey::Settings);
    }

    #[test]
    fn a_git_task_finishing_on_another_page_keeps_its_log_and_result() {
        let ui = MemoryView::default();
        let state = Rc::new(RefCell::new(initial_state()));
        let (sender, receiver) = control::event_channel();
        let out = EventSender::new(sender);
        let pump = super::super::UiPump::new(receiver, state.clone(), out.clone());
        apply_navigation(&ui, &state, &out, PageKey::Git, || {});
        ui.set_busy(true);
        state.borrow_mut().runtime = RuntimeMode::Git;
        apply_navigation(&ui, &state, &out, PageKey::Settings, || {});
        pump.out.channel.try_send(Event::Log("推送阶段".into())).unwrap();
        pump.out.channel.try_send(Event::GitDone("远端拒绝推送".into())).unwrap();
        pump.drain(&ui);

        assert!(ui.task_feedback.borrow().contains("远端拒绝推送"));
        apply_navigation(&ui, &state, &out, PageKey::Git, || {});
        assert_eq!(ui.get_status(), "远端拒绝推送");
        assert_eq!(ui.log_text.borrow().as_str(), "远端拒绝推送\n推送阶段");
    }

    #[test]
    fn file_tools_keep_separate_rules_and_invalid_drafts() {
        let ui = MemoryView::default();
        let state = Rc::new(RefCell::new(initial_state()));
        let (sender, _) = control::event_channel();
        let out = EventSender::new(sender);
        let choose = |tool| {
            apply_tool_switch(&ui, &state, &out, tool, || {});
        };
        state.borrow_mut().config.recursive = false;
        state.borrow_mut().invalid_rule_inputs.insert("max_depth".into(), "?".into());
        choose(Tool::Extract);
        assert!(state.borrow().config.recursive);
        assert!(state.borrow().invalid_rule_inputs.is_empty());
        state.borrow_mut().config.recursive = false;
        state.borrow_mut().invalid_rule_inputs.insert("max_depth".into(), "!".into());
        choose(Tool::Md);
        choose(Tool::Organizer);
        assert!(!state.borrow().config.recursive);
        assert_eq!(state.borrow().invalid_rule_inputs["max_depth"], "?");
        choose(Tool::Extract);
        assert!(!state.borrow().config.recursive);
        assert_eq!(state.borrow().invalid_rule_inputs["max_depth"], "!");
    }

    #[test]
    fn tool_cancel_does_not_cancel_component_initialization_or_another_tool() {
        let ui = MemoryView::default();
        let mut state = initial_state();
        let control = Arc::new(Control::default());
        let component = Arc::new(std::sync::atomic::AtomicBool::new(false));
        state.control = Some(control.clone());
        state.convert_init_cancel = Some(component.clone());
        state.runtime = RuntimeMode::Extract;
        ui.set_busy(true);
        ui.set_active_page(PageKey::Md);
        cancel_task(&ui, &state, false);
        assert!(!control.is_cancelled());
        ui.set_active_page(PageKey::Extract);
        cancel_task(&ui, &state, false);
        assert!(control.is_cancelled());
        assert!(ui.get_status().contains("正在取消"));
        assert!(!component.load(Ordering::Acquire));
    }

    #[test]
    fn file_tools_restore_their_own_directory_after_navigation() {
        let ui = MemoryView::default();
        let state = Rc::new(RefCell::new(initial_state()));
        let (sender, _) = control::event_channel();
        let out = EventSender::new(sender);
        let choose = |tool| {
            apply_tool_switch(&ui, &state, &out, tool, || {});
        };

        ui.directory.replace("整理草稿".into());
        choose(Tool::Extract);
        assert!(ui.get_directory().is_empty(), "解压不能沿用整理目录");
        ui.directory.replace("解压草稿".into());
        choose(Tool::Md);
        choose(Tool::Organizer);
        assert_eq!(ui.get_directory().as_str(), "整理草稿");
        choose(Tool::Extract);
        assert_eq!(ui.get_directory().as_str(), "解压草稿");
    }

    #[test]
    fn navigation_remains_usable_while_opening_the_install_wizard() {
        let state = Rc::new(RefCell::new(initial_state()));
        let ui = sync_model(&state, |action| {
            assert!(matches!(action, SyncAction::SettingsPage))
        });
        ui.set_active_page(PageKey::Organizer);
        ui.set_notice_text("等待更新".into());
        ui.set_update_install_pending(true);
        ui.invoke_navigation(PageKey::About);
        assert_eq!(ui.get_active_page(), PageKey::About);
        assert!(ui.get_notice_text().is_empty());
    }

    #[test]
    fn extract_count_confirmation_blocks_until_count_and_directory_edit_invalidates_it() {
        let state = Rc::new(RefCell::new(initial_state()));
        state.borrow_mut().tool = Tool::Extract;
        let (count_tx, count_rx) = mpsc::channel();
        let ui = sync_model(&state, move |action| {
            let SyncAction::Count(request) = action else {
                panic!("仅接受压缩包清点");
            };
            assert!(count_tx.send(request).is_ok());
        });
        ui.set_busy(true);
        ui.invoke_request_extract_start();
        assert_eq!(ui.get_confirm_kind(), 0);
        ui.set_busy(false);
        ui.invoke_request_extract_start();
        assert!(ui.get_error_text().as_str().contains("请先选择"));
        assert!(count_rx.try_recv().is_err());
        ui.set_directory("archives".into());
        ui.set_acknowledge(true);
        let (completed, result) = mpsc::channel();
        ui.invoke_request_extract_start();
        assert_eq!(ui.get_confirm_kind(), 1);
        assert!(ui.get_confirm_pending() && !ui.get_acknowledge());
        let worker = spawn_extract_count(
            count_rx.try_recv().unwrap(),
            |input, _, _, _| {
                assert_eq!(input, Path::new("archives"));
                Ok(ArchiveCount { archives: 2, ..ArchiveCount::default() })
            },
            |_| unreachable!(),
            move |event| assert!(completed.send(event).is_ok()),
        );
        assert!(ui.get_confirm_text().as_str().contains("正在清点压缩包"));
        assert!(ui.get_confirm_text().as_str().contains("永久删除"));
        let generation = state.borrow().extract_generation;
        ui.set_active_page(PageKey::Extract);
        ui.set_directory("".into());
        ui.invoke_root_edited();
        assert_eq!(ui.get_confirm_kind(), 0);
        assert!(!ui.get_confirm_pending() && !ui.get_ready());
        assert!(state.borrow().extract_generation > generation);
        worker.join().unwrap();
        let Event::ExtractCount(counted, count) = result.try_recv().unwrap() else {
            panic!("缺少清点回包")
        };
        assert_eq!(counted, generation);
        assert!(result.try_recv().is_err());

        ui.set_directory("new-archives".into());
        ui.invoke_request_extract_start();
        let current = count_rx.try_recv().unwrap().generation;
        let (sender, receiver) = control::event_channel();
        let pump = super::super::UiPump::new(receiver, state, EventSender::new(sender));
        pump.handle_extract_count(&ui, counted, count);
        assert!(ui.get_confirm_pending());
        assert!(ui.get_confirm_text().as_str().contains("正在清点"));
        pump.handle_extract_count(&ui, current, Ok(ArchiveCount::default()));
        assert!(ui.get_confirm_pending());
        assert!(ui.get_confirm_text().as_str().contains("未发现可处理"));
        pump.handle_extract_count(&ui, current, Err("无法读取压缩包目录".into()));
        assert_eq!(ui.get_confirm_kind(), 0);
        assert!(ui.get_error_text().as_str().contains("无法读取压缩包目录"));
    }

    #[test]
    fn stale_plan_cannot_open_apply_confirmation_before_debounce_revalidates() {
        let state = Rc::new(RefCell::new(initial_state()));
        state.borrow_mut().task = Some("plan".into());
        let ui = sync_model(&state, |action| {
            assert!(matches!(action, SyncAction::DebounceDirectory(_)))
        });
        ui.set_has_task(true);
        ui.set_ready(true);
        ui.set_acknowledge(true);
        ui.set_directory("new-directory".into());
        ui.set_summary("扫描到 2 个文件".into());
        ui.invoke_root_edited();
        ui.invoke_request_apply();
        assert_eq!(ui.get_confirm_kind(), 0);
        // 旧计划即使迟到回报就绪也不能执行，新分析匹配当前目录后才能确认。
        ui.set_ready(true);
        ui.invoke_request_apply();
        assert_eq!(ui.get_confirm_kind(), 0);
        {
            let mut state = state.borrow_mut();
            state.organizer_task_revision = state.organizer_draft_revision;
        }
        ui.invoke_request_apply();
        assert_eq!(ui.get_confirm_kind(), 2);
        assert!(!ui.get_acknowledge());
        assert!(ui
            .get_confirm_text()
            .as_str()
            .contains("目标目录：new-directory"));
        assert!(ui
            .get_confirm_text()
            .as_str()
            .contains("只执行「整理计划」中已勾选"));
    }

    #[test]
    fn invalid_rule_text_blocks_execution_and_correction_replaces_raw_draft_in_place() {
        let state = Rc::new(RefCell::new(initial_state()));
        let ui = rule_model(&state);
        {
            let mut state = state.borrow_mut();
            state.tool = Tool::Extract;
            state.section = "解压".into();
        }
        ui.invoke_toggle_advanced(true);
        let current_row = |key: &str| {
            ui.get_rules()
                .iter()
                .find(|row| row.key.as_str() == key)
                .unwrap()
        };
        let saved = state.borrow().config.reserve_bytes;
        ui.set_ready(true);
        ui.invoke_rule_text("reserve_bytes".into(), "1XB".into());
        assert_eq!(state.borrow().config.reserve_bytes, saved);
        assert_eq!(current_row("reserve_bytes").value.as_str(), "1XB");
        assert!(ui.get_error_text().as_str().contains("整数字节"));
        assert!(!ui.get_ready());
        ui.invoke_toggle_advanced(false);
        assert_eq!(ui.get_rules().row_count(), 0);
        ui.invoke_toggle_advanced(true);
        assert_eq!(current_row("reserve_bytes").value.as_str(), "1XB");

        ui.set_confirm_kind(1);
        ui.set_confirm_pending(true);
        ui.invoke_rule_text("reserve_bytes".into(), "1.5 KiB".into());
        assert_eq!(state.borrow().config.reserve_bytes, 1536);
        assert_eq!(current_row("reserve_bytes").value.as_str(), "1536");
        assert!(ui.get_error_text().is_empty());
        assert_eq!(ui.get_confirm_kind(), 0);
        assert!(!ui.get_confirm_pending());

        let old_depth = state.borrow().config.max_depth;
        ui.invoke_rule_text("max_depth".into(), "4294967296".into());
        assert_eq!(state.borrow().config.max_depth, old_depth);
        assert_eq!(current_row("max_depth").value.as_str(), "4294967296");
        assert!(ui.get_error_text().as_str().contains("非负整数"));

        ui.invoke_select_section(1);
        ui.invoke_rule_text("exclusions".into(), "build/**".into());
        assert_eq!(state.borrow().config.exclusions, "build/**");
        assert_eq!(current_row("exclusions").value.as_str(), "build/**");
        assert!(ui.get_notice_text().as_str().contains("排除路径规则"));
    }

    #[test]
    fn superseded_directory_debounce_does_not_disable_newly_revalidated_plan() {
        let ui = MemoryView::default();
        let state = Rc::new(RefCell::new(initial_state()));
        state.borrow_mut().task = Some("plan".into());
        let (sender, _) = control::event_channel();
        let out = EventSender::new(sender);
        ui.set_has_task(true);
        ui.directory.replace("analysis-root".into());
        let generation = directory_edited(&ui, &state, &out).unwrap();

        apply_tool_switch(&ui, &state, &out, Tool::Md, || {});
        {
            // 模拟新分析已接管，再切回申请就绪快照；失效的旧计划不再发起校验。
            let mut state = state.borrow_mut();
            state.organizer_task_revision = state.organizer_draft_revision;
        }
        apply_tool_switch(&ui, &state, &out, Tool::Organizer, || {});
        assert_ne!(state.borrow().idle_directory_generation.get(), generation);
        let mut config = serde_json::to_value(&state.borrow().config).unwrap();
        config.as_object_mut().unwrap().remove("theme");
        super::super::apply_plan_readiness(
            &ui,
            &state.borrow(),
            Some(&super::super::PlanSnapshot {
                status: Some("ready".into()),
                config_json: Some(config),
                root_matches: true,
                requested_directory: "analysis-root".into(),
                summary: None,
            }),
        );
        assert!(ui.get_ready());
        revalidate_edited_directory(&ui, &state.borrow(), &out, generation);
        assert!(
            ui.get_ready(),
            "旧目录计时器不能在新快照已就绪后重新禁用执行"
        );
        assert!(ui.get_status().as_str().contains("可以确认执行"));

        let generation = directory_edited(&ui, &state, &out).unwrap();
        revalidate_edited_directory(&ui, &state.borrow(), &out, generation);
        assert!(
            state.borrow().readiness_status_pending.get(),
            "当前编辑的去抖仍须发起校验"
        );
    }

    #[test]
    fn rule_section_keeps_visible_rows_in_step_with_highlight_and_restores_draft_on_return() {
        let state = Rc::new(RefCell::new(initial_state()));
        let ui = rule_model(&state);
        state.borrow_mut().tool = Tool::Extract;
        ui.invoke_toggle_advanced(true);
        ui.invoke_select_section(-1);
        assert_eq!(ui.get_section(), 0);
        ui.invoke_rule_text("max_depth".into(), "invalid".into());
        ui.invoke_select_section(1);
        assert_eq!(ui.get_section(), 1);
        assert!(ui.get_rules().iter().any(|row| row.key == "exclusions"));
        ui.invoke_select_section(2);
        assert_eq!(ui.get_section(), 1);
        assert!(!ui.get_rules().iter().any(|row| row.key == "max_depth"));
        ui.invoke_select_section(0);
        assert!(ui
            .get_rules()
            .iter()
            .any(|row| row.key == "max_depth" && row.value == "invalid"));
    }

    #[test]
    fn organizer_sections_show_the_current_global_policy_without_changing_overrides() {
        let state = Rc::new(RefCell::new(initial_state()));
        let ui = rule_model(&state);
        ui.invoke_toggle_advanced(true);
        ui.invoke_select_section(2);
        ui.invoke_rule_choice("junk_delete".into(), 1);
        for (index, permanent) in [(0, false), (1, true), (0, false)] {
            ui.invoke_select_section(3);
            ui.invoke_rule_choice("global_delete".into(), index);
            ui.invoke_select_section(0);
            assert_eq!(ui.get_organizer_permanent_delete(), permanent);
            ui.invoke_select_section(2);
            assert_eq!(ui.get_organizer_permanent_delete(), permanent);
            let cleanup = ui.get_rules().iter().find(|row| row.key == "junk_delete").unwrap();
            assert_eq!(cleanup.index, 1, "全局方式不能覆盖已明确选择的单项保留");
        }
    }

    #[test]
    fn cleanup_choice_updates_its_hint_and_survives_disabling_the_dependent_rule() {
        let state = Rc::new(RefCell::new(initial_state()));
        let ui = rule_model(&state);
        ui.invoke_select_section(2);
        ui.invoke_toggle_advanced(true);
        let row = |key: &str| ui.get_rules().iter().find(|row| row.key.as_str() == key);
        assert!(row("temp_delete").is_none());
        ui.invoke_rule_bool("clean_temp".into(), true);
        assert!(row("clean_temp").unwrap().checked);
        assert_eq!(row("temp_delete").unwrap().index, 0);
        ui.invoke_rule_choice("temp_delete".into(), 1);
        assert_eq!(row("temp_delete").unwrap().index, 1);
        assert!(row("temp_delete")
            .unwrap()
            .hint
            .as_str()
            .contains("其他清理规则或去重仍可能列出删除项"));
        ui.invoke_rule_choice("temp_delete".into(), 99);
        ui.invoke_rule_choice("不存在的规则".into(), 0);
        assert_eq!(row("temp_delete").unwrap().index, 1);
        ui.invoke_rule_bool("clean_temp".into(), false);
        assert!(!row("clean_temp").unwrap().checked);
        assert_eq!(row("temp_delete").unwrap().index, 1);
        ui.invoke_rule_choice("temp_delete".into(), 0);
        assert!(row("temp_delete").is_none());

        ui.set_ready(true);
        ui.invoke_rule_bool("不存在的规则".into(), true);
        assert!(ui.get_error_text().as_str().contains("未知设置"));
        assert!(ui.get_ready(), "失败的编辑不得把有效计划标成已过期");
    }

    #[cfg(windows)]
    #[test]
    fn window_close_confirms_before_cancelling_visual_transfer() {
        let state = Rc::new(RefCell::new(initial_state()));
        let host = MemoryLifecycle::default();
        let (ui, _pending, approval) = lifecycle_model_with_close(&state, &host);
        let cancellation = Arc::new(jchtools_visual_transfer::Cancellation::new());
        let stop = Arc::clone(&cancellation);
        ui.on_visual_transfer_stop(move || {
            stop.cancel();
        });
        ui.set_visual_transfer_active(true);
        assert!(matches!(
            handle_window_close(Some(&ui), &state, false, &approval, || host.exit_loop()),
            slint::CloseRequestResponse::KeepWindowShown
        ));
        assert!(ui.get_close_confirming());
        assert!(!cancellation.is_cancelled());
        assert!(!state.borrow().close_after);
        ui.invoke_confirmed(3);
        assert!(cancellation.is_cancelled());
        assert!(state.borrow().close_after);
        assert_eq!(host.0.exits.get(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn window_confirmation_rechecks_new_work_before_signalling_cancellation() {
        let state = Rc::new(RefCell::new(initial_state()));
        let host = MemoryLifecycle::default();
        let (ui, _pending, approval) = lifecycle_model_with_close(&state, &host);
        let engine = Arc::new(Control::default());
        state.borrow_mut().control = Some(engine.clone());
        let close = || handle_window_close(Some(&ui), &state, false, &approval, || host.exit_loop());
        assert!(matches!(close(), slint::CloseRequestResponse::KeepWindowShown));
        assert!(ui.get_close_confirm_text().contains("目录整理"));

        let meeting = ui.global::<jchtools_ui::Meeting<'_>>();
        meeting.set_pending(true);
        ui.invoke_confirmed(3);
        assert!(!engine.is_cancelled() && !state.borrow().close_after);
        assert!(ui.get_notice_text().contains("新的任务"));
        ui.set_close_confirming(false);

        close();
        let mut publication = ui.get_file_server_view();
        publication.pending = true;
        ui.set_file_server_view(publication.clone());
        ui.invoke_confirmed(3);
        assert!(!engine.is_cancelled() && !state.borrow().close_after);
        assert!(ui.get_notice_text().contains("文件服务器正在提交发布配置"));
        ui.set_close_confirming(false);
        assert!(matches!(close(), slint::CloseRequestResponse::KeepWindowShown));
        assert!(!ui.get_close_confirming());

        publication.pending = false;
        ui.set_file_server_view(publication);
        close();
        assert!(ui.get_close_confirm_text().contains("会议预约前台操作"));
        ui.invoke_confirmed(3);
        assert!(engine.is_cancelled() && state.borrow().close_after);
        state.borrow_mut().control = None;
        assert!(!super::super::ui_state::take_close_after_if_idle(&ui, &state));
        meeting.set_pending(false);
        assert!(super::super::ui_state::take_close_after_if_idle(&ui, &state));
        assert_eq!(host.0.exits.get(), 0, "未收到安全终态时不能直接退出");
    }

    #[test]
    fn lifecycle_reports_safe_pause_cancel_and_window_close_conditions() {
        let state = Rc::new(RefCell::new(initial_state()));
        let host = MemoryLifecycle::default();
        let (ui, _pending, approval) = lifecycle_model_with_close(&state, &host);
        let control = Arc::new(Control::default());
        state.borrow_mut().control = Some(control.clone());
        state.borrow_mut().runtime = RuntimeMode::Git;
        ui.invoke_pause_task();
        assert!(ui.get_status().as_str().contains("不支持暂停"));
        assert!(!ui.get_paused() && !control.is_paused());
        state.borrow_mut().runtime = RuntimeMode::Extract;
        ui.invoke_pause_task();
        assert!(ui.get_paused() && control.is_paused());
        assert!(ui.get_status().as_str().contains("完成后暂停"));
        ui.invoke_pause_task();
        assert!(!ui.get_paused() && !control.is_paused());
        assert_eq!(ui.get_status().as_str(), "继续处理");

        ui.set_convert_initializing(true);
        ui.set_acknowledge(true);
        assert!(matches!(
            handle_window_close(Some(&ui), &state, true, &approval, || unreachable!()),
            slint::CloseRequestResponse::KeepWindowShown
        ));
        assert_eq!(ui.get_confirm_kind(), 0);
        assert!(matches!(
            handle_window_close(Some(&ui), &state, false, &approval, || unreachable!()),
            slint::CloseRequestResponse::KeepWindowShown
        ));
        assert!(ui.get_close_confirming());
        assert!(ui.get_acknowledge() && !control.is_cancelled());
        assert!(ui.get_close_confirm_text().as_str().contains("不会自动回滚"));

        host.0.paused.set(true);
        ui.invoke_confirmed(3);
        assert!(!control.is_cancelled());
        host.0.paused.set(false);
        ui.invoke_confirmed(3);
        assert!(control.is_cancelled());
        assert!(state.borrow().close_after);
        assert!(ui.get_status().as_str().contains("完成当前安全操作后关闭"));

        state.borrow_mut().control = None;
        ui.set_convert_initializing(false);
        let exited = Cell::new(false);
        assert!(matches!(
            handle_window_close(Some(&ui), &state, false, &approval, || exited.set(true)),
            slint::CloseRequestResponse::KeepWindowShown
        ));
        assert!(!exited.get());
        assert!(super::super::ui_state::take_close_after_if_idle(&ui, &state));
        assert!(!super::super::ui_state::take_close_after_if_idle(&ui, &state));
    }

    #[test]
    fn confirmed_file_tasks_run_preflight_and_cancellation_before_the_host_starts_work() {
        let state = Rc::new(RefCell::new(initial_state()));
        let host = MemoryLifecycle::default();
        let (ui, _pending) = lifecycle_model(&state, &host);
        state.borrow_mut().task = Some("ready-plan".into());
        ui.set_ready(true);
        ui.set_active_page(PageKey::Organizer);
        ui.invoke_confirmed(1);
        host.0.paused.set(true);
        ui.invoke_confirmed(2);
        assert!(host.0.file_tasks.borrow().is_empty() && !ui.get_busy());
        host.0.paused.set(false);

        state.borrow_mut().plan_page_pending = true;
        ui.invoke_confirmed(2);
        assert!(host.0.file_tasks.borrow().is_empty() && !ui.get_busy());
        assert!(ui.get_error_text().as_str().contains("等待更新后的计划"));
        state.borrow_mut().plan_page_pending = false;
        ui.set_notice_text("分析阶段的 Git 项目说明".into());
        ui.invoke_confirmed(2);
        assert!(ui.get_busy() && !ui.get_ready() && state.borrow().applying);
        assert_eq!(ui.get_notice_text().as_str(), "分析阶段的 Git 项目说明");
        assert!(ui.get_error_text().is_empty());
        ui.invoke_confirmed(2);
        assert_eq!(
            host.0.file_tasks.borrow().len(),
            1,
            "重复确认不能提交第二个执行"
        );
        let organizer = state.borrow().control.clone().unwrap();
        ui.invoke_cancel_task();
        assert!(organizer.is_cancelled());
        assert!(ui.get_status().as_str().contains("不会继续后续操作"));

        // 前一个任务已收尾；下一个不能继承取消、旧错误或隔离计数。
        state.borrow_mut().control = None;
        state.borrow_mut().tool = Tool::Extract;
        state.borrow_mut().config.max_entries = 0;
        ui.set_busy(false);
        ui.set_active_page(PageKey::Extract);
        ui.set_directory("archives".into());
        ui.set_confirm_kind(1);
        ui.set_acknowledge(true);
        ui.set_confirm_pending(true);
        ui.set_quarantined_count(7);
        ui.invoke_confirmed(1);
        ui.set_confirm_pending(false);
        ui.invoke_confirmed(0);
        ui.set_acknowledge(false);
        ui.invoke_confirmed(1);
        assert!(!ui.get_busy());
        assert_eq!(host.0.file_tasks.borrow().len(), 1);

        ui.set_acknowledge(true);
        ui.invoke_confirmed(1);
        assert!(!ui.get_busy());
        assert!(ui.get_error_text().as_str().contains("压缩包条目上限"));
        assert_eq!(ui.get_quarantined_count(), 7);

        state.borrow_mut().config.max_entries = 100;
        ui.invoke_confirmed(1);
        assert_eq!(host.0.file_tasks.borrow().len(), 2);
        assert!(ui.get_busy() && state.borrow().extracting);
        assert!(ui.get_error_text().is_empty() && ui.get_quarantined_count() == 0);
        assert!(!state.borrow().control.as_ref().unwrap().is_cancelled());
    }

    #[test]
    fn plan_filter_and_checkbox_disable_execution_until_database_results_arrive() {
        let state = Rc::new(RefCell::new(initial_state()));
        let host = MemoryLifecycle::default();
        let (ui, pending) = lifecycle_model(&state, &host);
        ui.set_directory("input".into());
        ui.set_ready(true);
        ui.invoke_filter_plan("move".into());
        assert!(ui.get_ready(), "没有任务时不应清掉当前界面");

        state.borrow_mut().task = Some("plan".into());
        state.borrow_mut().page_starts = vec![0, 101];
        ui.set_plan_prev_enabled(true);
        ui.set_plan_next_enabled(true);
        ui.set_plan_page_label("第 1 页".into());
        ui.invoke_plan_page(1);
        assert!(!ui.get_ready());
        assert_eq!(ui.get_plan_page_label().as_str(), "第 1 页");
        assert!(ui.get_plan_next_enabled());
        ui.invoke_filter_plan("delete".into());
        assert_eq!(ui.get_plan_page_label().as_str(), "加载中…");
        assert!(!ui.get_plan_prev_enabled() && !ui.get_plan_next_enabled());
        let requests = host.0.pages.borrow();
        let [(_, _, next), (task, directory, filtered)] = requests.as_slice() else {
            panic!("无任务时没有分页请求，切换筛选后从首页加载");
        };
        assert_eq!(task, Path::new("plan"));
        assert_eq!(directory, "input");
        assert_eq!(next.page.as_ref().unwrap().start, 101);
        assert_eq!(
            filtered.page.as_ref().unwrap().filter.as_deref(),
            Some("delete")
        );
        assert_eq!(filtered.page.as_ref().unwrap().page, 0);

        ui.set_plans(
            Rc::new(VecModel::from(vec![PlanRow {
                id: "21".into(),
                selected: true,
                state: "待执行".into(),
                ..PlanRow::default()
            }]))
            .into(),
        );
        ui.set_ready(true);
        ui.set_plan_editable(true);
        ui.invoke_plan_toggle("21".into(), false);
        assert!(!ui.get_ready());
        let row = ui.get_plans().row_data(0).unwrap();
        assert!(!row.selected);
        assert_eq!(row.state.as_str(), "已取消勾选");
        assert_eq!(state.borrow().pending_selection, 1);
        assert_eq!(
            pending.try_recv().unwrap(),
            (PathBuf::from("plan"), 21, false)
        );
        drop(pending);
        ui.invoke_plan_toggle("21".into(), true);
        assert!(!ui.get_ready());
        assert!(matches!(
            host.0.results.borrow().as_slice(),
            [Event::SelectionSaved(task, None, Some(error))]
                if task == Path::new("plan") && error.contains("保存勾选时后台操作意外退出")
        ));
    }

    #[test]
    fn cancelling_delete_before_git_filter_uses_selected_confirmation_counts() {
        use super::super::{load_plan_state, organizer_engine, Summary, UiPump};

        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path()).unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let state = Rc::new(RefCell::new(initial_state()));
        db.set("root", &canonical.to_str().unwrap()).unwrap();
        db.set("config", &state.borrow().config).unwrap();
        db.set("status", &"ready").unwrap();
        let summary = Summary {
            planned_delete: 1,
            planned_move: 1,
            planned_git: 1,
            ..Summary::default()
        };
        db.set("summary", &summary).unwrap();
        let delete = db.add_action(&Action {
            source: "old/duplicate.txt".into(),
            ..Action::default()
        }).unwrap();
        db.add_action(&Action {
            source: "old/repo".into(),
            target: Some("Git项目集合/repo".into()),
            kind: ActionKind::Move,
            ..Action::default()
        }).unwrap();

        let host = MemoryLifecycle::default();
        let (ui, pending) = lifecycle_model(&state, &host);
        let (sender, receiver) = control::event_channel();
        let out = EventSender::new(sender);
        let pump = UiPump::new(receiver, state.clone(), out.clone());
        wire_sync_with(&ui, &state, &out, |_, _, _| panic!("不能启动无关工作"));
        state.borrow_mut().task = Some(dir.path().into());
        ui.set_directory(dir.path().to_str().unwrap().into());
        ui.set_summary(super::super::plan::organizer_summary(&summary).into());
        ui.set_ready(true);
        ui.set_plan_editable(true);
        ui.set_plans(Rc::new(VecModel::from(vec![PlanRow {
            id: delete.to_string().into(),
            selected: true,
            state: "待执行".into(),
            ..PlanRow::default()
        }])).into());

        ui.invoke_plan_toggle(delete.to_string().into(), false);
        let (task, id, selected) = pending.try_recv().unwrap();
        assert!(matches!(save_plan_selection(task, id, selected), Event::SelectionSaved(_, Some(_), None)));
        organizer_engine::recompute_plan(dir.path()).unwrap();
        state.borrow_mut().pending_selection = 0;
        // 依赖重算已提交，但带新摘要的旧筛选结果尚未显示。
        ui.invoke_filter_plan("git_project".into());
        ui.invoke_request_apply();
        assert_eq!(ui.get_confirm_kind(), 0);
        assert!(!ui.get_plan_editable(), "新筛选加载时旧删除行不能再勾选");
        ui.invoke_plan_toggle(delete.to_string().into(), true);
        assert!(pending.try_recv().is_err());
        assert!(!ui.get_plans().row_data(0).unwrap().selected);

        let (task, input, query) = host.0.pages.borrow_mut().pop().unwrap();
        let (sender, receiver) = control::event_channel();
        let sync = Arc::clone(&state.borrow().plan_load);
        load_plan_state(&EventSender::new(sender), &sync, task, input, query);
        let Event::PlanPage(task, rows, page, generation, filter, state_generation, snapshot) =
            receiver.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("应收到 Git 项目的计划页");
        };
        pump.handle_plan_page(&ui, task, rows, page, generation, filter.as_deref(),
                              state_generation, snapshot.as_ref());
        assert!(ui.get_ready());
        assert_eq!(ui.get_plans().row_count(), 1);
        assert_eq!(ui.get_plans().row_data(0).unwrap().source.as_str(), "old/repo");
        ui.invoke_request_apply();
        assert_eq!(ui.get_confirm_kind(), 2);
        let text = ui.get_confirm_text();
        assert!(text.contains("原计划：删除 1 项 · 移动 1 项"));
        assert!(text.contains("当前勾选：删除 0 项 · 移动 1 项"));
    }

    #[test]
    fn report_open_attempts_only_existing_task_and_surfaces_os_failure_without_clearing_it() {
        let host = MemoryLifecycle::default();
        let state = Rc::new(RefCell::new(initial_state()));
        let (ui, _pending) = lifecycle_model(&state, &host);
        ui.invoke_open_report();
        assert!(host.0.reports.borrow().is_empty());
        assert!(ui.get_error_text().is_empty());
        state.borrow_mut().task = Some("task-report".into());
        host.0.report_error.set(true);
        ui.invoke_open_report();
        assert_eq!(ui.get_error_text().as_str(), "拒绝访问报告目录");
        assert_eq!(
            state.borrow().task.as_deref(),
            Some(Path::new("task-report"))
        );
        ui.set_error_text("上一反馈已读".into());
        host.0.report_error.set(false);
        ui.invoke_open_report();
        assert_eq!(
            host.0.reports.borrow().as_slice(),
            [PathBuf::from("task-report"), PathBuf::from("task-report")]
        );
        assert_eq!(ui.get_error_text().as_str(), "上一反馈已读");
    }

    #[test]
    fn search_uses_localized_name_and_case_insensitive_summary() {
        let rows = search_tool_rows("递归解压");
        assert!(rows.iter().any(|row| row.page == PageKey::Extract));
        assert!(!rows.iter().any(|row| row.page == PageKey::Organizer));
        let rows = search_tool_rows("mArKdOwN");
        assert!(rows
            .iter()
            .any(|row| row.name.as_str().contains("Markdown")));
        assert!(search_tool_rows("not-a-tool-or-description").is_empty());
        assert!(search_tool_rows("")
            .iter()
            .any(|row| row.page == PageKey::Organizer));
    }

    #[test]
    fn extract_confirmation_ignores_unstartable_requests_and_labels_each_count() {
        let mut state = initial_state();
        assert!(extract_count_request(&mut state, true, "dir")
            .unwrap()
            .is_none());
        state
            .invalid_rule_inputs
            .insert("max_depth".into(), "?".into());
        assert!(extract_count_request(&mut state, false, "dir")
            .err()
            .unwrap()
            .to_string()
            .contains("非负整数"));
        state.invalid_rule_inputs.clear();
        state.config.max_depth = 0;
        assert!(extract_count_request(&mut state, false, "dir")
            .err()
            .unwrap()
            .to_string()
            .contains("嵌套层数"));
        state.config.max_depth = 1;
        assert!(extract_count_request(&mut state, false, "")
            .err()
            .unwrap()
            .to_string()
            .contains("请先选择"));
        assert_eq!(state.extract_generation, 0);

        let first = extract_count_request(&mut state, false, "old")
            .unwrap()
            .unwrap();
        let latest = extract_count_request(&mut state, false, "new")
            .unwrap()
            .unwrap();
        assert_eq!(latest.directory, Path::new("new"));
        assert!(first.generation < latest.generation);
        assert!(matches!(
            extract_count_event(latest.generation, || Ok(ArchiveCount::default())),
            Event::ExtractCount(gen, Ok(ArchiveCount { archives: 0, .. }))
                if gen == state.extract_generation
        ));
        assert!(matches!(
            extract_count_event(first.generation, || Err(anyhow::anyhow!("无权读取目录"))),
            Event::ExtractCount(gen, Err(error)) if gen != state.extract_generation && error.contains("无权读取")
        ));
        assert!(matches!(
            extract_count_event(latest.generation, || panic!("内部细节")),
            Event::ExtractCount(_, Err(error)) if error == "清点压缩包时后台操作意外退出"
        ));
    }

    #[test]
    fn rule_text_only_enables_units_on_capacity_fields() {
        let specs = super::super::rules::specs().unwrap();
        let spec = |key| specs.iter().find(|spec| spec.key == key);
        assert!(matches!(
            classify_rule_text(spec("reserve_bytes"), "1.5 KiB"),
            RuleText::Number(1536)
        ));
        assert!(matches!(
            classify_rule_text(spec("max_entries"), "3 KiB"),
            RuleText::InvalidNumber
        ));
        assert!(matches!(
            classify_rule_text(spec("max_entries"), "3"),
            RuleText::Number(3)
        ));
        assert!(matches!(
            classify_rule_text(spec("exclusions"), "*.tmp"),
            RuleText::Text
        ));
    }

    #[test]
    fn plan_confirmation_distinguishes_selected_work_from_original_summary() {
        let config = Config {
            global_delete: DeleteMode::Keep,
            ..Config::default()
        };
        let confirm = organizer_confirmation("data", "原计划：删除 3 项", &config);
        assert!(confirm.contains("目标目录：data"));
        assert!(confirm.contains("只执行「整理计划」中已勾选"));
        assert!(confirm.contains("包含已取消勾选的项目"));
        assert!(confirm.contains("原计划：删除 3 项"));
        assert!(confirm.contains("重复副本：保留"));
        assert!(confirm.contains("空目录：永久删除"));
    }

    #[test]
    fn pause_uses_running_tool_not_the_current_page() {
        let mut state = initial_state();
        assert_eq!(toggle_pause(&state), None);
        let control = Arc::new(Control::default());
        state.control = Some(control.clone());
        for runtime in [RuntimeMode::Git, RuntimeMode::MarkdownConverter] {
            state.runtime = runtime;
            assert_eq!(toggle_pause(&state), None);
            assert!(!control.is_paused());
        }
        state.tool = Tool::Git;
        state.runtime = RuntimeMode::Organizer;
        assert_eq!(toggle_pause(&state), Some(true));
        assert!(control.is_paused());
        assert_eq!(toggle_pause(&state), Some(false));
        assert!(!control.is_paused());
    }

    #[test]
    fn queued_selection_invalidates_old_snapshot_before_save_and_rejects_stale_task_write() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path()).unwrap();
        db.set("status", &"ready").unwrap();
        let id = db
            .add_action(&Action {
                id: 0,
                kind: ActionKind::Delete,
                source: "duplicate".into(),
                target: None,
                reason: String::new(),
                expected: None,
                keeper: None,
                hash: None,
                mode: DeleteMode::Keep,
                selected: true,
                state: "pending".into(),
            })
            .unwrap();
        let state = RefCell::new(initial_state());
        let (sender, receiver) = mpsc::channel();
        let row_id = id.to_string();
        let ignore_row = |_| {};
        assert!(
            queue_plan_selection(&state, &sender, &row_id, false, Some(false), ignore_row)
                .is_none()
        );
        state.borrow_mut().task = Some(dir.path().into());
        assert!(
            queue_plan_selection(&state, &sender, "not-an-id", false, Some(false), ignore_row)
                .is_none()
        );
        assert!(
            queue_plan_selection(&state, &sender, &row_id, false, Some(true), ignore_row).is_none()
        );
        state.borrow_mut().plan_recompute_inflight = 1;
        assert!(
            queue_plan_selection(&state, &sender, &row_id, false, Some(false), ignore_row)
                .is_none()
        );
        assert!(receiver.try_recv().is_err());
        assert_eq!(state.borrow().pending_selection, 0);
        state.borrow_mut().plan_recompute_inflight = 0;
        assert!(
            queue_plan_selection(&state, &sender, &row_id, false, Some(false), ignore_row)
                .is_none()
        );
        assert!(state.borrow().plan_page_pending);
        assert_eq!(state.borrow().pending_selection, 1);
        let sync = state.borrow().plan_load.clone();
        assert!(sync.page.load(Ordering::Acquire) > 0 && sync.state.load(Ordering::Acquire) > 0);
        let (task, row, selected) = receiver.try_recv().unwrap();
        let result = save_plan_selection(task, row, selected);
        assert!(
            matches!(result, Event::SelectionSaved(_, Some((saved, false)), None) if saved == id)
        );
        assert!(!db.action(id).unwrap().selected);

        db.set("status", &"running").unwrap();
        let result = save_plan_selection(dir.path().into(), id, true);
        assert!(
            matches!(result, Event::SelectionSaved(_, None, Some(error)) if error.contains("只能修改待确认"))
        );
        assert!(!db.action(id).unwrap().selected);
        drop(receiver);
        let result = queue_plan_selection(&state, &sender, &row_id, true, Some(false), ignore_row);
        assert!(
            matches!(result, Some(Event::SelectionSaved(_, None, Some(error))) if error.contains("后台操作意外退出"))
        );
    }

    #[test]
    fn pagination_waits_for_a_real_cursor_and_filter_change_discards_old_cursors() {
        let shared = Rc::new(RefCell::new(initial_state()));
        let (request, pages) = mpsc::channel();
        let ui = sync_model(&shared, move |action| {
            let SyncAction::FailPage(page) = action else {
                panic!("仅接受失败列表分页")
            };
            request.send(page).unwrap();
        });
        shared.borrow_mut().fail_page_starts = vec![0, 50];
        ui.invoke_fail_page(1);
        assert!(pages.try_recv().is_err());
        shared.borrow_mut().extract_task = Some("failed".into());
        ui.invoke_fail_page(1);
        assert_eq!(pages.try_recv().unwrap(), 1);
        assert_eq!(shared.borrow().fail_page, 0, "结果返回前保留当前页");
        shared.borrow_mut().fail_page = 1;
        ui.invoke_fail_page(1);
        assert!(pages.try_recv().is_err());
        ui.invoke_fail_page(-1);
        assert_eq!(pages.try_recv().unwrap(), 0);
        let mut state = shared.borrow_mut();

        assert!(filter_plan_page(&mut state, "move").is_none());
        state.task = Some("plan".into());
        state.plan_filter = Some("move".into());
        state.page_starts = vec![0, 101, 201];
        state.page = 1;
        let (_, query) = turn_plan_page(&mut state, 1).unwrap();
        let next = query.page.unwrap();
        assert_eq!((state.page, next.page, next.start), (1, 2, 201));
        assert_eq!(next.filter.as_deref(), Some("move"));
        assert!(state.plan_page_pending);
        state.page = 2;
        assert!(turn_plan_page(&mut state, 1).is_none());
        let (_, query) = filter_plan_page(&mut state, "delete").unwrap();
        assert_eq!(query.page.unwrap().filter.as_deref(), Some("delete"));
        assert_eq!(state.page, 0);
        assert!(turn_plan_page(&mut state, 1).is_none());
        let (_, query) = filter_plan_page(&mut state, "").unwrap();
        assert!(query.page.unwrap().filter.is_none() && state.plan_filter.is_none());
    }

    #[test]
    fn directory_edit_invalidates_count_and_idle_results_before_plan_debounce() {
        let mut state = initial_state();
        let count = extract_count_request(&mut state, false, "old")
            .unwrap()
            .unwrap();
        let directory_gen = state.idle_directory_generation.get();
        assert!(edit_directory_state(&mut state, true).is_some());
        assert_ne!(state.extract_generation, count.generation);
        assert_ne!(state.idle_directory_generation.get(), directory_gen);
        state.tool = Tool::Extract;
        assert!(edit_directory_state(&mut state, true).is_none());
        state.tool = Tool::Organizer;
        assert!(edit_directory_state(&mut state, false).is_none());
    }

    #[test]
    fn closing_cancels_each_running_phase_and_waits_for_safe_completion() {
        let mut state = initial_state();
        let control = Arc::new(Control::default());
        let conversion = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let initialization = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let snap = Arc::new(std::sync::atomic::AtomicBool::new(false));
        state.control = Some(control.clone());
        state.convert_cancel = Some(conversion.clone());
        state.convert_init_cancel = Some(initialization.clone());
        state.snap_init_cancel = Some(snap.clone());
        let state = RefCell::new(state);
        let ui = MemoryView::default();
        state.borrow_mut().close_after = true;
        stop_for_window_close(None, &state);
        assert!(!super::super::ui_state::take_close_after_if_idle(&ui, &state));
        assert!(control.is_cancelled());
        assert!([conversion, initialization, snap]
            .iter()
            .all(|flag| flag.load(Ordering::Acquire)));
        {
            let mut state = state.borrow_mut();
            state.control = None;
            state.convert_cancel = None;
            state.convert_init_cancel = None;
            state.snap_init_cancel = None;
        }
        assert!(super::super::ui_state::take_close_after_if_idle(&ui, &state));
    }

    #[test]
    fn queued_plan_edits_commit_in_order_even_if_one_target_has_disappeared() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path()).unwrap();
        db.set("status", &"ready").unwrap();
        let id = db
            .add_action(&Action {
                id: 0,
                kind: ActionKind::Delete,
                source: "candidate".into(),
                target: None,
                reason: String::new(),
                expected: None,
                keeper: None,
                hash: None,
                mode: DeleteMode::Keep,
                selected: true,
                state: "pending".into(),
            })
            .unwrap();
        let (user, queue) = mpsc::channel();
        for (row, selected) in [(id, false), (id + 1, false), (id, true)] {
            user.send((dir.path().to_path_buf(), row, selected))
                .unwrap();
        }
        drop(user);
        let mut delivered = Vec::new();
        save_queued_selections(queue, |event| delivered.push(event));
        let [Event::SelectionSaved(_, Some((first, false)), None), Event::SelectionSaved(failed, None, Some(error)), Event::SelectionSaved(_, Some((last, true)), None)] =
            delivered.as_slice()
        else {
            panic!("应按顺序保留每次反馈，未找到的项不能阻断后续保存");
        };
        assert_eq!((*first, *last), (id, id));
        assert_eq!(failed, dir.path());
        assert!(error.contains("选择未改变"));
        assert!(db.action(id).unwrap().selected);
    }

    #[test]
    fn destroyed_window_close_still_cancels_the_active_task_and_exits() {
        let state = RefCell::new(initial_state());
        let running = Arc::new(Control::default());
        state.borrow_mut().control = Some(running.clone());
        let exited = Cell::new(false);
        let result = handle_window_close(None, &state, true, &CloseApproval::default(), || {
            assert!(running.is_cancelled(), "事件循环退出前必须通知运行中的任务");
            exited.set(true);
        });
        assert!(matches!(result, slint::CloseRequestResponse::HideWindow));
        assert!(exited.get());
    }

    #[test]
    fn drag_only_moves_after_restore_uses_actual_native_anchor_and_accepts_local_fallback() {
        struct Surface {
            maximized: Cell<bool>,
            restore_requested: Cell<bool>,
            position: Cell<(f64, f64)>,
            scale: Cell<f64>,
        }

        impl DragWindow for Surface {
            fn scale(&self) -> f64 {
                self.scale.get()
            }
            fn maximized(&self) -> bool {
                self.maximized.get()
            }
            fn origin(&self) -> (f64, f64) {
                self.position.get()
            }
            fn restore(&self) {
                self.restore_requested.set(true);
            }
            fn move_to(&self, position: slint::PhysicalPosition) {
                self.position
                    .set((f64::from(position.x), f64::from(position.y)));
            }
        }

        let window = Surface {
            maximized: Cell::new(true),
            restore_requested: Cell::new(false),
            position: Cell::new((0.0, 0.0)),
            scale: Cell::new(1.0),
        };
        move_window_drag(&window, None, || panic!("未按下时不应访问指针"), (0.0, 0.0));
        let mut drag = start_window_drag(&window, || Some((400.0, 500.0)), (0.0, 0.0));
        assert!(
            !window.restore_requested.get(),
            "单击不得先还原，否则会破坏双击切换"
        );
        move_window_drag(
            &window,
            Some(&mut drag),
            || Some((410.0, 510.0)),
            (0.0, 0.0),
        );
        assert!(window.restore_requested.get());
        assert_eq!(window.position.get(), (0.0, 0.0));

        // 模拟系统完成窗口还原，下一次移动仅重建锚点。
        window.maximized.set(false);
        window.position.set((10.0, 20.0));
        move_window_drag(
            &window,
            Some(&mut drag),
            || Some((415.0, 519.0)),
            (0.0, 0.0),
        );
        assert_eq!(window.position.get(), (10.0, 20.0));
        move_window_drag(
            &window,
            Some(&mut drag),
            || Some((426.0, 515.0)),
            (0.0, 0.0),
        );
        assert_eq!(window.position.get(), (21.0, 16.0));

        let mut next = start_window_drag(&window, || None, (3.0, 7.0));
        move_window_drag(&window, Some(&mut next), || None, (13.0, 5.0));
        assert_eq!(window.position.get(), (31.0, 14.0));
        // 窗口移动后，相同的局部位置对应继续移动的屏幕指针。
        move_window_drag(&window, Some(&mut next), || None, (13.0, 5.0));
        assert_eq!(window.position.get(), (41.0, 12.0));
        move_window_drag(&window, Some(&mut next), || Some((46.0, 19.0)), (5.0, 7.0));
        assert_eq!(window.position.get(), (43.0, 12.0));
        move_window_drag(&window, Some(&mut next), || None, (3.0, 7.0));
        assert_eq!(window.position.get(), (43.0, 12.0));
        window.scale.set(1.5);
        window.position.set((-400.0, 25.0));
        let mut scaled = start_window_drag(&window, || Some((-370.0, 40.0)), (20.0, 10.0));
        move_window_drag(&window, Some(&mut scaled), || None, (24.0, 8.0));
        assert_eq!(window.position.get(), (-394.0, 22.0));
    }

    #[test]
    fn drag_reanchors_after_restore_and_saturates_display_coordinates() {
        let mut drag = WindowDrag {
            origin: (0.0, 0.0),
            press: (10.0, 4.0),
            restoring: true,
        };
        assert!(matches!(
            update_drag(&mut drag, (15.0, 9.0), || true, || unreachable!()),
            DragUpdate::Restore
        ));
        assert!(matches!(
            update_drag(&mut drag, (20.0, 15.0), || false, || (100.0, 200.0)),
            DragUpdate::Reanchored
        ));
        assert!(matches!(
            update_drag(&mut drag, (24.5, 2.0), || unreachable!(), || unreachable!()),
            DragUpdate::Move(position) if (position.x, position.y) == (105, 187)
        ));
        assert!(matches!(
            update_drag(&mut drag, (1e20, -1e20), || unreachable!(), || unreachable!()),
            DragUpdate::Move(position) if (position.x, position.y) == (i32::MAX, i32::MIN)
        ));
    }
}
