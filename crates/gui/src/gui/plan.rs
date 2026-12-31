//! 计划页与就绪快照：后台取数请求、快照分类与计划行显示辅助（自 gui.rs 拆分）。
use super::ui_pump::PumpView;
use super::{
    invalidate, patch_rule_row, Arc, Config, Database, Event, EventSender, Ordering, Path, PathBuf,
    PlanLoadSync, PlanRow, PlanSnapshot, Rc, RefCell, Result, State, Tool, VecModel,
};
use anyhow::Context;
use jchtools_file_core::model::{bytes, SelectedFileActions, Summary};
use slint::Model;

/// 计划页请求参数：起始 action id、页码与筛选（`None`=全部）。
pub(super) struct PlanPageRequest {
    pub(super) start: i64,
    pub(super) page: usize,
    pub(super) filter: Option<String>,
}

/// 计划 worker 的取数口径：页面、就绪快照与摘要都取自同一次开库（界面线程不开库，H-02）。
pub(super) struct PlanQuery {
    /// `None`=只取就绪快照，不重载计划页（切工具、目录编辑、勾选保存后重算就绪）
    pub(super) page: Option<PlanPageRequest>,
    /// 连摘要一起取：勾选重算和失败收尾复用同一次开库，界面线程不再自己开库读摘要
    pub(super) summary: bool,
}

impl PlanQuery {
    /// 只取就绪快照，不重载计划页。
    pub(super) fn readiness() -> Self {
        Self {
            page: None,
            summary: false,
        }
    }
    /// 取指定页 + 就绪快照；`summary` 为真时同一次开库带回摘要。
    pub(super) fn page(start: i64, page: usize, filter: Option<String>, summary: bool) -> Self {
        Self {
            page: Some(PlanPageRequest {
                start,
                page,
                filter,
            }),
            summary,
        }
    }
}

/// 发起计划页/就绪快照加载：worker 线程开库取数，界面线程只等结果。
/// 目录原文在界面线程读一次随请求带走：快照落地时界面据此判断是否仍对应当前输入，
/// 因此界面线程既不打开任务库，也不做 canonicalize（H-02：网络盘与大目录不卡界面）。
pub(super) fn load_plan_state(
    out: &EventSender,
    plan_load: &Arc<PlanLoadSync>,
    path: PathBuf,
    directory: String,
    query: PlanQuery,
) {
    let (state_gen, page_gen) = next_plan_generations(plan_load, &query);
    let out = out.clone();
    std::thread::spawn(move || {
        load_plan_events(path, &directory, query, state_gen, page_gen, |event| {
            let _ = out.send(event);
        });
    });
}

fn next_plan_generations(plan_load: &PlanLoadSync, query: &PlanQuery) -> (u64, u64) {
    // 两类请求各自递增代际：同一会话里筛选/翻页/工具切换会并发发起多次请求，
    // 晚到的低代际结果不得覆盖当前视图。只取快照的请求不动页面代际（否则会把在途的
    // 页面结果误判为过期，列表永远填不上）。page_gen 仅页面请求分支使用。
    let state_gen = plan_load.state.fetch_add(1, Ordering::AcqRel) + 1;
    let page_gen = query
        .page
        .as_ref()
        .map(|_| plan_load.page.fetch_add(1, Ordering::AcqRel) + 1)
        .unwrap_or_default();
    (state_gen, page_gen)
}

fn read_plan<T>(
    path: &Path,
    directory: &str,
    with_summary: bool,
    read: impl FnOnce(&Database) -> Result<T>,
) -> Result<(PlanSnapshot, T)> {
    // 打开的是引擎已生成的任务库：缺失时报错，不静默新建空库。
    // 拦截 panic：否则失败事件缺失会让界面停在「加载中…」。
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let db = Database::open_existing(path)?;
        // 页面与就绪判定必须读取同一只读事务中的数据库选择。
        db.conn.execute_batch("BEGIN DEFERRED")?;
        let snapshot = plan_snapshot(&db, directory, with_summary)?;
        let value = read(&db)?;
        db.conn.execute_batch("COMMIT")?;
        Ok((snapshot, value))
    }))
    .unwrap_or_else(|_| Err(anyhow::anyhow!("计划加载时后台操作意外退出；请重试")))
}

fn load_plan_events(
    path: PathBuf,
    directory: &str,
    query: PlanQuery,
    state_gen: u64,
    page_gen: u64,
    mut emit: impl FnMut(Event),
) {
    let Some(request) = query.page else {
        let snapshot = read_plan(&path, directory, query.summary, |_| Ok(()))
            .ok()
            .map(|(snapshot, ())| snapshot);
        // 只取快照失败时不弹红条，通过缺失快照阻止执行。
        emit(Event::PlanState(path, state_gen, snapshot));
        return;
    };
    match read_plan(&path, directory, query.summary, |db| {
        let mut rows = db.actions_page_filtered(request.start, 101, request.filter.as_deref())?;
        let requested = db.requested_selections()?;
        for row in &mut rows {
            if !row.selected && row.state == "pending" && requested.contains(&row.id) {
                row.selected = true;
                row.state = "等待依赖".into();
                row.reason.push_str("；已勾选，依赖未满足时不执行，可取消勾选");
            }
        }
        Ok(rows)
    }) {
        Ok((snapshot, actions)) => emit(Event::PlanPage(
            path,
            actions,
            request.page,
            page_gen,
            request.filter,
            state_gen,
            Some(snapshot),
        )),
        Err(error) => {
            if request.page == 0 {
                // 筛选切换/换任务失败必须回空页，避免留下与筛选或任务不符的旧操作。
                emit(Event::PlanPage(
                    path,
                    Vec::new(),
                    request.page,
                    page_gen,
                    request.filter.clone(),
                    state_gen,
                    None,
                ));
            }
            // 失败提示带代际/筛选归属，不把过期错误报告到当前视图。
            emit(Event::PlanLoadFailed(
                format!("{error:#}"),
                page_gen,
                request.filter,
            ));
        }
    }
}

/// 任务库快照：一次开库读出就绪判定与（可选）摘要所需的全部字段。
/// `canonicalize` 与配置序列化都在 worker 线程完成，界面线程只拿纯数据比较（H-02）。
fn plan_snapshot(db: &Database, directory: &str, with_summary: bool) -> Result<PlanSnapshot> {
    // 只保留目录整理实际使用的配置（R-03/R-04）：解压专属参数与主题不改变整理计划，
    // 界面侧按同一口径归一化后比较。
    let config_json = db.config().ok().and_then(|config| config.organizer_plan_json());
    Ok(PlanSnapshot {
        status: db.get::<String>("status").ok(),
        config_json,
        root_matches: db.get::<String>("root").is_ok_and(|root| {
            std::fs::canonicalize(Path::new(directory))
                .is_ok_and(|selected| selected == Path::new(&root))
        }),
        requested_directory: directory.to_string(),
        summary: if with_summary {
            Some(db.summary().context("无法读取整理计划摘要")?)
        } else {
            None
        },
    })
}

/// 计划就绪四态：Ready=任务在就绪态且配置/目录一致；Changed=规则或目录与计划不一致；
/// Finished=任务已执行/取消/失败等非就绪态；Unavailable=任务库读不到（快照缺失）。
/// 四态决定界面文案与按钮/勾选可用性（C-11 如实展示）。
#[derive(Clone, Copy)]
pub(super) enum PlanReadyState {
    Ready,
    Changed,
    Finished,
    Unavailable,
}

impl PlanReadyState {
    /// 状态栏文案：不谎报改动，也不把读不到库说成任务已结束。
    pub(super) fn status_text(self) -> &'static str {
        match self {
            PlanReadyState::Ready => "目录与当前计划一致，可以确认执行",
            PlanReadyState::Changed => "规则或目录已改变，请重新分析后再执行",
            PlanReadyState::Finished => "上次任务已结束；如需再次整理请重新分析",
            PlanReadyState::Unavailable => "无法读取任务库；请重新分析后再执行",
        }
    }
    /// 勾选是否可编辑：只有已结束或读不到库才禁用——这两种情况的勾选必然写不进任务库
    /// （fail-closed：库不可访问时不允许编辑）。
    pub(super) fn editable(self) -> bool {
        matches!(self, PlanReadyState::Ready | PlanReadyState::Changed)
    }
}

/// 由「worker 快照 + 当前界面配置/目录」判定就绪状态：纯比较，不开库、不做 canonicalize（H-02）。
/// 快照对应的目录输入已不是当前输入、或库内配置/根目录与当前不一致时按「已改变」处理
/// （fail-closed：宁可按未就绪显示，也不凭陈旧数据放行执行）。
pub(super) fn classify_plan_snapshot(
    snapshot: Option<&PlanSnapshot>,
    directory: &str,
    config: &Config,
) -> PlanReadyState {
    let Some(snapshot) = snapshot else {
        // 任务库不可访问按不可执行处理：目录可能被移动或删除，需重新分析。
        return PlanReadyState::Unavailable;
    };
    // 快照描述的是发起请求时的目录输入：用户之后改了目录（去抖重算尚未返回）时不得用它放行。
    if snapshot.requested_directory != directory {
        return PlanReadyState::Changed;
    }
    // 任务状态是第一道闸；缺失状态不能冒称任务已结束，也不能重新点亮 ready。
    let Some(status) = snapshot.status.as_deref() else {
        return PlanReadyState::Unavailable;
    };
    if status != "ready" {
        return PlanReadyState::Finished;
    }
    let Some(db_config) = snapshot.config_json.as_ref() else {
        return PlanReadyState::Changed;
    };
    let Ok(mut current) = serde_json::to_value(config) else {
        return PlanReadyState::Changed;
    };
    // 同一口径归一化两侧：解压专属参数与主题不参与整理计划比较（R-03/R-04），
    // 旧格式快照也能与当前配置对齐比较。
    Config::strip_organizer_plan_ignored(&mut current);
    let mut db_config = db_config.clone();
    Config::strip_organizer_plan_ignored(&mut db_config);
    if db_config == current && snapshot.root_matches {
        PlanReadyState::Ready
    } else {
        PlanReadyState::Changed
    }
}

/// 应用最新有效快照；目录/工具变化的状态反馈由界面持有，任一最新快照都能完成反馈。
pub(super) fn apply_plan_readiness(
    ui: &impl PumpView,
    state: &State,
    snapshot: Option<&PlanSnapshot>,
) {
    let (editable, ready, status) = readiness_update(state, snapshot, ui.get_directory().as_str());
    ui.set_plan_editable(editable);
    ui.set_ready(ready);
    if let Some(status) = status {
        ui.set_status(status.into());
    }
}

fn readiness_update(
    state: &State,
    snapshot: Option<&PlanSnapshot>,
    directory: &str,
) -> (bool, bool, Option<String>) {
    let draft_matches = super::ui_state::organizer_plan_matches_draft(state);
    let snapshot_outcome = classify_plan_snapshot(snapshot, directory, &state.config);
    let outcome = if !draft_matches && snapshot_outcome.editable() {
        PlanReadyState::Changed
    } else {
        snapshot_outcome
    };
    let rule_error = rule_validation_error(state, Tool::Organizer);
    let ready = matches!(outcome, PlanReadyState::Ready)
        && rule_error.is_none()
        && !state.plan_page_pending
        && state.pending_selection == 0
        && state.plan_recompute_inflight == 0
        && !state.plan_recompute_failed;
    let status = (state.tool == Tool::Organizer && state.readiness_status_pending.replace(false))
        .then(|| match &rule_error {
            Some(error) => rule_error_status(error),
            None => outcome.status_text().to_string(),
        });
    (draft_matches && !state.plan_recompute_failed && outcome.editable(), ready, status)
}

/// 附录 D：仅当前工具实际启用的数字字段参与门禁。
pub(super) fn invalid_number_error(state: &State, tool: Tool) -> Option<String> {
    let owner = match tool {
        Tool::Extract => "extract",
        Tool::Organizer => "organizer",
        Tool::Md
        | Tool::Git
        | Tool::MarkdownConverter
        | Tool::SnapOcr
        | Tool::CodeAgent
        | Tool::ScheduledTasks
        | Tool::SystemPressure
        | Tool::CrossClipboard
        | Tool::Meeting
        | Tool::WeLinkForwarding => return None,
        #[cfg(windows)]
        Tool::RedZoneClipboard => return None,
        #[cfg(windows)]
        Tool::ProxyManagement | Tool::VisualTransfer | Tool::FileServer => return None,
    };
    if state.invalid_rule_inputs.is_empty() {
        return None;
    }
    let specs = match super::rules::specs() {
        Ok(specs) => specs,
        Err(error) => return Some(error.to_string()),
    };
    specs.iter().find_map(|spec| {
        if !state.invalid_rule_inputs.contains_key(&spec.key)
            || !spec.tools.iter().any(|item| item == owner)
            || (spec.key == "large_threshold_bytes" && !state.config.large_files)
        {
            return None;
        }
        Some(format!(
            "{}：{}",
            spec.title,
            if spec.unit.as_deref() == Some("bytes") {
                "需要非负数字，可选单位 B/KiB/MiB/GiB/TiB（换算后须为整数字节且不超出允许范围）"
            } else {
                "需要输入非负整数，且不得超出允许范围"
            }
        ))
    })
}

/// 当前工具实际启用的规则校验错误：非法数字草稿优先，其次配置本身校验失败。
/// 目录整理页与状态栏共用这一口径，避免规则非法时仍显示「可以开始」。
pub(super) fn rule_validation_error(state: &State, tool: Tool) -> Option<String> {
    invalid_number_error(state, tool).or_else(|| {
        super::rules::validate_tool_config(&state.config, tool)
            .err()
            .map(|error| format!("{error:#}"))
    })
}

/// 规则校验失败时的底部状态前缀；目录整理页据此禁用主按钮。
pub(super) const RULE_ERROR_STATUS_PREFIX: &str = "规则需修正";

pub(super) fn rule_error_status(error: &str) -> String {
    format!("{RULE_ERROR_STATUS_PREFIX}：{error}")
}

/// 目录整理页与确认框共用的任务摘要：压缩为四行，页面无需滚动即可看到实际
/// 执行结果，同时保留原计划、当前勾选与永久删除口径（C-01/C-11/S-06）。
pub(super) fn organizer_summary(summary: &Summary) -> String {
    let selected = summary
        .selected_file_actions
        .unwrap_or(SelectedFileActions {
            delete: summary.planned_delete,
            move_count: summary.planned_move,
        });
    format!(
        "扫描 {} 个文件 / {} · 候选逻辑大小 {}\n原计划：删除 {} 项 · 移动 {} 项（含 Git 项目 {} 项）· 空目录复查 {} 项\n当前勾选：删除 {} 项 · 移动 {} 项\n实际：已永久删除 {} 项 / {}（不经回收站，不可由本软件恢复）· 已移动 {} 项 · 跳过 {} 项 · 错误 {} 项",
        summary.scanned, bytes(summary.scanned_bytes),
        bytes(summary.candidate_bytes),
        summary.planned_delete, summary.planned_move, summary.planned_git,
        summary.planned_empty, selected.delete, selected.move_count,
        summary.deleted, bytes(summary.permanent_bytes),
        summary.moved, summary.skipped, summary.errors
    )
}

pub(super) fn retain_invalid_number(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    key: &str,
    value: &str,
) {
    let error = {
        let mut s = state.borrow_mut();
        s.invalid_rule_inputs
            .insert(key.to_string(), value.to_string());
        invalid_number_error(&s, s.tool)
    };
    patch_rule_row(ui, key, |row| row.value = value.into());
    invalidate(ui, &state.borrow());
    ui.set_error_text(error.unwrap_or_default().into());
}

/// 计划页事件是否可应用：代际须仍是 latest，且 filter 与当前视图一致。
/// page 不再要求与 UI 预置值一致：翻页采用「先加载、成功再提交」，加载期间 state.page 仍是旧页。
pub(super) fn plan_page_event_accepted(
    event_gen: u64,
    latest: u64,
    event_filter: Option<&str>,
    ui_filter: Option<&str>,
) -> bool {
    event_gen == latest && event_filter == ui_filter
}

/// 文件操作阶段只统计仍勾选且待执行的项目。实空复查在独立收尾阶段计数。
pub(super) fn count_selected_pending(task: &Path) -> Result<u64> {
    let db = Database::open_existing(task)?;
    let n: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM actions WHERE selected=1 AND state='pending' AND kind <> '\"empty_directory\"'",
        [],
        |r| r.get(0),
    )?;
    // COUNT(*) 恒非负，max(0) 仅防御损坏库；转换在 64 位平台无损。
    Ok(u64::try_from(n.max(0)).unwrap_or(0))
}

/// C-11：计划行状态的中文显示。未勾选且尚未执行的计划行按勾选实际状态显示
/// 「已取消勾选」，重新勾选恢复「待执行」（勾选即时生效，不必等执行阶段）。
/// 任务库存英文状态（done/skipped/failed，engine 执行后回写），读取链在此翻译成中文；
/// 旧任务库可能已存中文，别名一并保留。终态行不会落入「待执行/已取消勾选」，
/// 等待依赖的显式选择也允许用户撤回。
pub(super) fn plan_row_state(selected: bool, stored: &str) -> &str {
    match stored {
        "等待依赖" if !selected => "已取消勾选",
        "pending" | "待执行" | "unselected" | "已取消勾选" => {
            if selected {
                "待执行"
            } else {
                "已取消勾选"
            }
        }
        "done" | "已执行" => "已执行",
        "skipped" | "已跳过" => "已跳过",
        "failed" | "执行失败" => "执行失败",
        other => other,
    }
}

/// 按数值 id 在计划模型中定位行并就地修改（首行命中即停）；模型不是预期的
/// VecModel 时静默不动。id 比较只有这一处实现：按数值比较避免每行拼一次
/// id.to_string()（分配次数与行数同阶），也避免按字符串比较时跨任务误匹配
/// 相同 id 的行（action id 是各任务库各自的 rowid）。
fn mutate_plan_model(
    plans: &slint::ModelRc<PlanRow>,
    id: i64,
    mutate: impl FnOnce(&mut PlanRow),
) -> bool {
    let Some(model) = plans.as_any().downcast_ref::<VecModel<PlanRow>>() else {
        return false;
    };
    for i in 0..model.row_count() {
        if let Some(mut row) = model.row_data(i) {
            if row.id.as_str().parse::<i64>() == Ok(id) {
                mutate(&mut row);
                model.set_row_data(i, row);
                return true;
            }
        }
    }
    false
}

/// 勾选切换时就地更新该行：勾选值与状态显示同时改，避免「取消勾选后仍显示待执行」
/// 到数据库事件回来前的不一致；保存失败时由 SelectionSaved/重载恢复数据库真值。
pub(super) fn patch_plan_row(ui: &impl PumpView, id: i64, selected: bool) {
    patch_plan_model(&ui.get_plans(), id, selected);
}

fn patch_plan_model(plans: &slint::ModelRc<PlanRow>, id: i64, selected: bool) {
    mutate_plan_model(plans, id, |row| {
        row.selected = selected;
        row.state = plan_row_state(selected, row.state.as_str()).into();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use jchtools_file_core::{
        config::DeleteMode,
        model::{Action, ActionKind, Summary},
    };

    #[test]
    fn page_snapshot_uses_current_selection_and_filter_after_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::create(dir.path()).unwrap();
        let selected_dir = std::fs::canonicalize(dir.path()).unwrap();
        let input = dir.path().to_str().unwrap();
        let config = Config::default();
        database.set("status", &"ready").unwrap();
        database.set("config", &config).unwrap();
        database
            .set("root", &selected_dir.to_str().unwrap())
            .unwrap();
        database
            .set(
                "summary",
                &Summary {
                    scanned: 7,
                    ..Summary::default()
                },
            )
            .unwrap();
        let add = |source: &str, kind| {
            database
                .add_action(&Action {
                    id: 0,
                    kind,
                    source: source.into(),
                    target: None,
                    reason: String::new(),
                    expected: None,
                    keeper: None,
                    hash: None,
                    mode: DeleteMode::Keep,
                    selected: true,
                    state: "pending".into(),
                })
                .unwrap()
        };
        let before = add("cursor", ActionKind::Delete);
        add("move", ActionKind::Move);
        let after = add("delete", ActionKind::Delete);
        database.set_selected(after, false).unwrap();
        let (sender, receiver) = crate::gui::control::event_channel();
        let out = EventSender::new(sender);
        let sync = Arc::new(PlanLoadSync::default());
        for query in [
            PlanQuery::page(before, 1, Some("delete".into()), true),
            PlanQuery::readiness(),
        ] {
            load_plan_state(&out, &sync, dir.path().into(), input.to_owned(), query);
        }
        drop(out);
        let mut events = Vec::new();
        while let Ok(event) = receiver.recv_timeout(std::time::Duration::from_secs(5)) {
            events.push(event);
        }
        // 只约束快照的新旧关系，不假定两个后台读取的完成顺序。
        events.sort_by_key(|event| matches!(event, Event::PlanState(..)));

        let [Event::PlanPage(
            task,
            rows,
            1,
            loaded_page_gen,
            Some(filter),
            older,
            Some(page_snapshot),
        ), Event::PlanState(_, newer, Some(current_snapshot))] = events.as_slice()
        else {
            panic!("分页与独立就绪请求应各自得到快照");
        };
        assert_eq!(task, dir.path());
        assert!(*older < *newer);
        assert!(plan_page_event_accepted(
            *loaded_page_gen,
            sync.page.load(Ordering::Acquire),
            Some(filter),
            Some("delete")
        ));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, after);
        assert!(!rows[0].selected);
        assert_eq!(page_snapshot.summary.as_ref().unwrap().scanned, 7);
        assert!(current_snapshot.summary.is_none());
        let rethemed = Config {
            theme: "dark".into(),
            ..config
        };
        assert!(matches!(
            classify_plan_snapshot(Some(current_snapshot), input, &rethemed),
            PlanReadyState::Ready
        ));
    }

    #[test]
    fn missing_database_clears_only_first_page_and_never_creates_a_task() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().to_str().unwrap();
        let mut events = Vec::new();
        for (query, page_gen) in [
            (PlanQuery::page(0, 0, Some("move".into()), false), 7),
            (PlanQuery::page(50, 1, Some("delete".into()), false), 8),
            (PlanQuery::readiness(), 0),
        ] {
            load_plan_events(dir.path().into(), input, query, 12, page_gen, |event| {
                events.push(event)
            });
        }
        let [Event::PlanPage(_, rows, 0, 7, Some(filter), 12, None), Event::PlanLoadFailed(first_error, 7, Some(first_filter)), Event::PlanLoadFailed(next_error, 8, Some(next_filter)), Event::PlanState(_, 12, None)] =
            events.as_slice()
        else {
            panic!("首页清空、后续页保留，独立快照失败不弹红条");
        };
        assert!(rows.is_empty());
        assert_eq!(
            (filter.as_str(), first_filter.as_str(), next_filter.as_str()),
            ("move", "move", "delete")
        );
        assert!(first_error.contains("任务库文件不存在"));
        assert!(next_error.contains("任务库文件不存在"));
        assert!(!dir.path().join("task.sqlite3").exists());
    }

    #[test]
    fn required_summary_failure_never_returns_a_ready_plan_page() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path()).unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        db.set("status", &"ready").unwrap();
        db.set("root", &root.to_str().unwrap()).unwrap();
        db.set("config", &Config::default()).unwrap();
        db.set("summary", &"不可解析的摘要").unwrap();

        let mut events = Vec::new();
        load_plan_events(
            dir.path().into(),
            dir.path().to_str().unwrap(),
            PlanQuery::page(0, 0, Some("git_project".into()), true),
            4,
            3,
            |event| events.push(event),
        );
        assert!(
            matches!(
                events.as_slice(),
                [Event::PlanPage(_, rows, 0, 3, Some(filter), 4, None),
                 Event::PlanLoadFailed(error, 3, Some(failed_filter))]
                    if rows.is_empty() && filter == "git_project" && failed_filter == filter
                        && error.contains("摘要")
            ),
            "缺少必需摘要时不得发出可用于确认的计划页"
        );
    }

    #[test]
    fn ready_snapshot_cannot_bypass_selection_or_stale_page_gates() {
        let mut state = super::super::run::initial_state();
        let ui = super::super::ui_pump::MemoryView::default();
        ui.directory.replace("input".into());
        let mut config = serde_json::to_value(&state.config).unwrap();
        config.as_object_mut().unwrap().remove("theme");
        let mut snapshot = PlanSnapshot {
            status: Some("ready".into()),
            config_json: Some(config),
            root_matches: true,
            requested_directory: "input".into(),
            summary: None,
        };
        let publish = |state: &State, snapshot: Option<&PlanSnapshot>| {
            apply_plan_readiness(&ui, state, snapshot);
            (*ui.plan_editable.borrow(), ui.get_ready(), ui.get_status())
        };
        let ready = |state: &State| publish(state, Some(&snapshot));

        state.tool = Tool::Md;
        state.readiness_status_pending.set(true);
        ui.set_status("正在合并 MD".into());
        assert_eq!(ready(&state).2.as_str(), "正在合并 MD");
        state.tool = Tool::Organizer;
        let (editable, can_execute, status) = ready(&state);
        assert!(editable && can_execute);
        assert!(status.as_str().contains("可以确认执行"));
        ui.set_status("来自较新的操作".into());
        assert_eq!(ready(&state).2.as_str(), "来自较新的操作");

        state.plan_page_pending = true;
        assert!(!ready(&state).1);
        state.plan_page_pending = false;
        state.pending_selection = 1;
        assert!(!ready(&state).1);
        state.pending_selection = 0;
        state.plan_recompute_inflight = 1;
        assert!(!ready(&state).1);
        state.plan_recompute_inflight = 0;
        state.plan_recompute_failed = true;
        assert!(!ready(&state).1);
        state.plan_recompute_failed = false;
        state
            .invalid_rule_inputs
            .insert("hash_workers".into(), "x".into());
        assert!(!ready(&state).1);
        state.invalid_rule_inputs.clear();
        assert!(ready(&state).1);

        snapshot.config_json = None;
        state.readiness_status_pending.set(true);
        let (editable, can_execute, status) = publish(&state, Some(&snapshot));
        assert!(editable && !can_execute);
        assert!(status.as_str().contains("请重新分析"));
        snapshot.status = Some("done".into());
        state.readiness_status_pending.set(true);
        let (editable, can_execute, status) = publish(&state, Some(&snapshot));
        assert!(!editable && !can_execute);
        assert!(status.as_str().contains("上次任务已结束"));
        state.readiness_status_pending.set(true);
        let (editable, can_execute, status) = publish(&state, None);
        assert!(!editable && !can_execute);
        assert!(status.as_str().contains("无法读取任务库"));
    }

    #[test]
    fn checkbox_edits_only_the_matching_row_and_preserves_other_states() {
        let row = |id: &str, state: &str| PlanRow {
            id: id.into(),
            state: state.into(),
            selected: true,
            ..PlanRow::default()
        };
        let plans: slint::ModelRc<_> = Rc::new(VecModel::from(vec![
            row("73", "已跳过"),
            row("42", "待执行"),
        ]))
        .into();
        patch_plan_model(&plans, 42, false);
        assert_eq!(plans.row_data(0).unwrap().state.as_str(), "已跳过");
        assert!(plans.row_data(0).unwrap().selected);
        let changed = plans.row_data(1).unwrap();
        assert!(!changed.selected);
        assert_eq!(changed.state.as_str(), "已取消勾选");

        patch_plan_model(&plans, 99, true);
        assert!(!plans.row_data(1).unwrap().selected);
        patch_plan_model(&plans, 42, true);
        assert!(plans.row_data(1).unwrap().selected);
        assert_eq!(plans.row_data(1).unwrap().state.as_str(), "待执行");
    }

    #[test]
    fn organizer_summary_keeps_actual_results_within_four_lines() {
        let summary = Summary {
            scanned: 3,
            scanned_bytes: 2048,
            planned_delete: 1,
            planned_move: 2,
            planned_git: 1,
            planned_empty: 4,
            selected_file_actions: Some(jchtools_file_core::model::SelectedFileActions {
                delete: 0,
                move_count: 1,
            }),
            candidate_bytes: 1024,
            deleted: 1,
            permanent_bytes: 1024,
            moved: 2,
            skipped: 5,
            errors: 6,
            ..Summary::default()
        };
        let text = organizer_summary(&summary);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(text.contains("扫描 3 个文件 / 2.00 KiB"), "{text}");
        assert!(
            text.contains("原计划：删除 1 项 · 移动 2 项（含 Git 项目 1 项）· 空目录复查 4 项"),
            "{text}"
        );
        assert!(text.contains("当前勾选：删除 0 项 · 移动 1 项"), "{text}");
        assert!(
            text.contains(
                "实际：已永久删除 1 项 / 1.00 KiB（不经回收站，不可由本软件恢复）· 已移动 2 项 · 跳过 5 项 · 错误 6 项"
            ),
            "{text}"
        );
    }

    #[test]
    fn invalid_rule_status_overrides_ready_plan_announcement() {
        let mut state = super::super::run::initial_state();
        let ui = super::super::ui_pump::MemoryView::default();
        ui.directory.replace("input".into());
        let mut config = serde_json::to_value(&state.config).unwrap();
        config.as_object_mut().unwrap().remove("theme");
        let snapshot = PlanSnapshot {
            status: Some("ready".into()),
            config_json: Some(config),
            root_matches: true,
            requested_directory: "input".into(),
            summary: None,
        };
        state
            .invalid_rule_inputs
            .insert("hash_workers".into(), "abc".into());
        state.readiness_status_pending.set(true);
        apply_plan_readiness(&ui, &state, Some(&snapshot));
        assert!(!*ui.ready.borrow());
        assert!(
            ui.get_status().starts_with(RULE_ERROR_STATUS_PREFIX),
            "{}",
            ui.get_status()
        );
        assert!(ui.get_status().contains("哈希并行线程"));
    }
}
