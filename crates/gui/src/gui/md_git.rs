//! MD 整理与 Git 工具的运行流程与回调接线（自 gui.rs 拆分）。
use super::task_flow::{pick_directory, reset_task_run, DirectoryChoice};
use jchtools_file_core::control::TaskCancelled;
use super::{
    git_tools, md_tools, normalize_output_name, parse_size_bytes, AppWindow, Arc, ComponentHandle,
    Control, Event, EventSender, GitShared, Instant, Ordering, PageKey, Path, PathBuf, Rc,
    RefCell, Result, RuntimeMode, SharedString, State, BACKOFF_UNIT,
};
use std::{
    sync::Mutex,
    thread::{self, JoinHandle},
};

#[cfg_attr(test, derive(Clone))]
enum MdPending {
    Merge {
        root: PathBuf,
        recursive: bool,
        output: PathBuf,
    },
    Split {
        input: PathBuf,
        limit: u64,
        out_dir: PathBuf,
    },
}

enum MdPrepared {
    Merge {
        entries: Vec<md_tools::MergeEntry>,
        output: PathBuf,
    },
    Split {
        parts: md_tools::PreparedSplit<md_tools::SplitPlan>,
        total: usize,
        limit: u64,
        out_dir: PathBuf,
    },
}

/// 一次 MD 操作的关联上下文；预检与确认后的发布共享同一份有序计划。
#[derive(Clone)]
pub(super) struct MdConfirmation {
    prepared: Arc<Mutex<Option<MdPrepared>>>,
    span: tracing::Span,
    started: Instant,
    split: bool,
}

impl MdConfirmation {
    fn new(split: bool) -> Self {
        Self {
            prepared: Arc::new(Mutex::new(None)),
            span: jchtools_foundation::logging::operation_span("gui_worker", "md_task"),
            started: Instant::now(),
            split,
        }
    }

    pub(super) fn is_split(&self) -> bool {
        self.split
    }

    fn take_prepared(&self) -> Option<MdPrepared> {
        self.prepared.lock().ok()?.take()
    }

    pub(super) fn log_decision(&self, decision: &'static str) {
        let _entered = self.span.enter();
        tracing::info!(
            event = "gui_md_overwrite_decision",
            decision,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(self.started),
            "MD 覆盖决定"
        );
    }
}
/// MD 合并/拆分共用的进度回调工厂：FileStarted 更新分母并上屏状态文案，
/// FileCompleted 更新分母与完成计数（U-03/U-12：完成计数只由 FileCompleted 驱动，
/// 单文件任务开局不得显示 1/1）。两处的计数口径只有这一份实现。
fn md_progress_sink<'a>(
    control: &'a Control,
    emit: &'a dyn Fn(Event),
    status_text: impl Fn(usize, usize) -> String + 'a,
) -> impl Fn(md_tools::MdProgress) -> anyhow::Result<()> + 'a {
    move |event| {
        match event {
            md_tools::MdProgress::FileStarted(index, total) => {
                control.set_planned(u64::try_from(total).unwrap_or(0));
                emit(Event::Status(status_text(index, total)));
            }
            md_tools::MdProgress::FileCompleted(done, total) => {
                control.set_planned(u64::try_from(total).unwrap_or(0));
                control
                    .completed
                    .store(u64::try_from(done).unwrap_or(0), Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

enum MdPreflight {
    Empty(String),
    Ready(MdPrepared, Option<String>),
}

impl MdPending {
    fn prepare(
        self,
        control: &Control,
        emit: &dyn Fn(Event),
    ) -> anyhow::Result<MdPreflight> {
        match self {
            Self::Merge { root, recursive, output } => {
                tracing::info!(event = "gui_md_merge_requested", input = %root.display(), target = %output.display(), recursive, "开始合并预检");
                let entries = md_tools::scan_markdown(&root, recursive, Some(&output), control)?;
                control.set_planned(u64::try_from(entries.len()).unwrap_or(u64::MAX));
                emit(Event::Log(format!(
                    "扫描完成：找到 {} 个 .md 文件（{}），输出：{}",
                    entries.len(),
                    if recursive { "递归" } else { "不递归" },
                    output.display()
                )));
                if entries.is_empty() {
                    return Ok(MdPreflight::Empty(format!(
                        "所选范围内没有 .md 文件，未生成输出：{}",
                        root.display()
                    )));
                }
                let conflict = md_tools::output_entry_exists(&output).then(|| format!(
                    "输出文件已存在：{}；确认后将覆盖原内容（不可恢复），返回检查则不做任何写入",
                    output.display()
                ));
                Ok(MdPreflight::Ready(MdPrepared::Merge { entries, output }, conflict))
            }
            Self::Split { input, limit, out_dir } => {
                tracing::info!(event = "gui_md_split_requested", input = %input.display(), target = %out_dir.display(), limit, "开始拆分预检");
                let plan = md_tools::plan_splits(&input, limit, control)?;
                let total = plan.bounds.len();
                control.set_planned(u64::try_from(total).unwrap_or(u64::MAX));
                if total == 0 {
                    return Ok(MdPreflight::Empty(format!(
                        "输入文件为空（0 字节），没有可拆分的内容：{}",
                        input.display()
                    )));
                }
                let parts = md_tools::PreparedSplit::inspect(&input, plan, &out_dir, control)?;
                let conflicts = parts.conflicts();
                let conflict = (!conflicts.is_empty()).then(|| {
                    let examples = conflicts
                        .iter()
                        .take(3)
                        .filter_map(|path| path.file_name())
                        .map(std::ffi::OsStr::to_string_lossy)
                        .collect::<Vec<_>>()
                        .join("、");
                    format!(
                        "{} 个同名分片已存在于输出目录 {}（如 {}）",
                        conflicts.len(),
                        out_dir.display(),
                        examples
                    )
                });
                Ok(MdPreflight::Ready(MdPrepared::Split { parts, total, limit, out_dir }, conflict))
            }
        }
    }
}

impl MdPrepared {
    fn total(&self) -> usize {
        match self {
            Self::Merge { entries, .. } => entries.len(),
            Self::Split { total, .. } => *total,
        }
    }

    fn write(
        &self,
        overwrite: bool,
        control: &Control,
        emit: &dyn Fn(Event),
    ) -> anyhow::Result<String> {
        match self {
            Self::Merge { entries, output } => {
                let stats = md_tools::merge_markdown_with_events(
                    entries,
                    output,
                    overwrite,
                    control,
                    &md_progress_sink(control, emit, |index, total| {
                        format!("合并中：{index} / {total} 个文件")
                    }),
                )?;
                Ok(format!(
                    "合并完成：{} 个文件按创建时间顺序写入 {}",
                    stats.files,
                    output.display()
                ))
            }
            Self::Split { parts, total, limit, out_dir } => {
                parts.run(
                    overwrite,
                    control,
                    &md_progress_sink(control, emit, |index, total| {
                        format!("拆分中：{index} / {total} 片")
                    }),
                )?;
                Ok(format!(
                    "拆分完成：{total} 片写入 {}（每片不超过 {limit} 字节）",
                    out_dir.display()
                ))
            }
        }
    }
}

fn spawn_md_worker(job: MdJob, publish: impl Fn(Event) -> bool + Send + 'static) -> JoinHandle<()> {
    thread::spawn(move || job.run(publish))
}

fn submit_md(out: &EventSender, job: MdJob) {
    let out = out.clone();
    let _ = spawn_md_worker(job, move |event| out.send(event).is_ok());
}

enum MdWork {
    Prepare(MdPending),
    Overwrite(MdPrepared),
}

struct MdJob {
    work: MdWork,
    confirmation: MdConfirmation,
    control: Arc<Control>,
}

impl MdJob {
    fn preparing(pending: MdPending, confirmation: MdConfirmation, control: Arc<Control>) -> Self {
        Self { work: MdWork::Prepare(pending), confirmation, control }
    }

    fn run(self, publish: impl Fn(Event) -> bool) {
        let Self { work, confirmation, control } = self;
        execute_md_worker(
            &confirmation,
            &control,
            || {
                let emit = |event| { publish(event); };
                let text = match work {
                    MdWork::Prepare(pending) => match pending.prepare(&control, &emit)? {
                        MdPreflight::Empty(empty) => empty,
                        MdPreflight::Ready(prepared, None) => prepared.write(false, &control, &emit)?,
                        MdPreflight::Ready(prepared, Some(conflict)) => {
                            *confirmation.prepared.lock().map_err(|_| anyhow::anyhow!("MD 预检状态不可用"))? = Some(prepared);
                            return Ok(Event::MdNeedsConfirm(conflict));
                        }
                    },
                    MdWork::Overwrite(prepared) => prepared.write(true, &control, &emit)?,
                };
                Ok(Event::MdDone(text))
            },
            &publish,
        );
    }
}

fn execute_md_worker(
    confirmation: &MdConfirmation,
    control: &Control,
    body: impl FnOnce() -> anyhow::Result<Event>,
    send: impl FnOnce(Event) -> bool,
) {
    let _entered = confirmation.span.enter();
    let elapsed = || jchtools_foundation::logging::elapsed_ms(confirmation.started);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).unwrap_or_else(|_| {
        Err(anyhow::anyhow!("MD 整理后台操作意外退出；未完成的输出请手动检查"))
    });
    let completed = control.completed.load(Ordering::Relaxed);
    let event = match result {
        Ok(Event::MdNeedsConfirm(text)) => {
            tracing::info!(
                event = "gui_md_worker_completed",
                outcome = "confirmation_required",
                detail = %jchtools_foundation::logging::safe_error(&text),
                elapsed_ms = elapsed(),
                "MD 后台任务等待覆盖确认"
            );
            Event::MdNeedsConfirm(text)
        }
        Ok(event) => {
            tracing::info!(
                event = "gui_md_worker_completed",
                outcome = "completed",
                completed,
                elapsed_ms = elapsed(),
                "MD 后台任务完成"
            );
            event
        }
        Err(error) => {
            let detail = format!("{error:#}");
            let output = if confirmation.is_split() && completed > 0 {
                format!("本次已写入 {completed} 片，已写入的不会回滚")
            } else {
                "未写入正式输出".to_string()
            };
            if error.is::<TaskCancelled>() {
                tracing::info!(
                    event = "gui_md_worker_completed",
                    outcome = "cancelled",
                    completed,
                    detail = %jchtools_foundation::logging::safe_error(&detail),
                    elapsed_ms = elapsed(),
                    "MD 后台任务已取消"
                );
                Event::MdDone(format!("MD 整理已取消；{output}。{detail}"))
            } else {
                tracing::error!(
                    event = "gui_worker_failed",
                    stage = "task",
                    error_type = "worker_result",
                    completed,
                    detail = %jchtools_foundation::logging::safe_error(&detail),
                    elapsed_ms = elapsed(),
                    "MD 后台任务失败"
                );
                Event::Failed(format!("{detail}；{output}"))
            }
        }
    };
    if !send(event) {
        tracing::warn!(
            event = "gui_worker_delivery_failed",
            stage = "event_send",
            error_type = "gui_closed",
            elapsed_ms = elapsed(),
            "MD 后台结果无法投递到已关闭界面"
        );
    }
}

fn merge_input(
    root: &str,
    name: &str,
    out_dir: &str,
    recursive: bool,
) -> Result<MdPending, String> {
    if root.is_empty() {
        return Err("请先选择或输入要合并的目录".into());
    }
    let name = normalize_output_name(name)?;
    if out_dir.is_empty() {
        return Err("请填写输出目录（可用「选择目录…」指定）".into());
    }
    Ok(MdPending::Merge {
        root: PathBuf::from(root),
        recursive,
        output: Path::new(out_dir).join(name),
    })
}

fn reset_task_view(ui: &AppWindow, state: &RefCell<State>, runtime: RuntimeMode) -> Arc<Control> {
    let control = reset_task_run(&mut state.borrow_mut(), runtime);
    ui.set_busy(true);
    ui.set_paused(false);
    ui.set_error_text("".into());
    ui.set_log_text("".into());
    control
}

fn start_md(
    ui: &AppWindow,
    state: &RefCell<State>,
    exit_paused: bool,
    split: bool,
) -> Option<MdJob> {
    if exit_paused || ui.get_busy() || ui.get_confirm_kind() != 0 || state.borrow().close_after {
        return None;
    }
    let pending = if split {
        split_input(
            ui.get_md_split_file().as_str(),
            ui.get_md_split_size().as_str(),
            ui.get_md_split_unit(),
            ui.get_md_split_dir().as_str(),
        )
        .map(|(input, limit, out_dir)| MdPending::Split {
            input,
            limit,
            out_dir,
        })
    } else {
        merge_input(
            ui.get_md_input_dir().as_str(),
            ui.get_md_output_name().as_str(),
            ui.get_md_output_dir().as_str(),
            ui.get_md_recursive(),
        )
    };
    let pending = match pending {
        Ok(pending) => pending,
        Err(text) => {
            ui.set_error_text(text.into());
            return None;
        }
    };
    let output = match &pending {
        MdPending::Merge { output, .. } => output,
        MdPending::Split { out_dir, .. } => out_dir,
    };
    super::wiring::revoke_plan_for_write(ui, &mut state.borrow_mut(), output);
    let control = reset_task_view(ui, state, RuntimeMode::Md);
    ui.set_runtime_tool(PageKey::Md);
    let confirmation = MdConfirmation::new(split);
    state.borrow_mut().md_pending = Some(confirmation.clone());
    ui.set_progress(-1.0);
    ui.set_progress_note("".into());
    ui.set_status(match &pending {
        MdPending::Merge { .. } => "正在扫描并合并 Markdown 文件；原文件不会被改动".into(),
        MdPending::Split { limit, .. } => {
            format!("正在规划拆分边界（单文件上限 {limit} 字节）").into()
        }
    });
    Some(MdJob::preparing(pending, confirmation, control))
}

fn split_input(
    input: &str,
    size: &str,
    unit: i32,
    out_dir: &str,
) -> Result<(PathBuf, u64, PathBuf), String> {
    if input.is_empty() {
        return Err("请先选择要拆分的 .md 文件".into());
    }
    let input = PathBuf::from(input);
    if !input
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    {
        return Err("MD 拆分只接受 .md 文件".into());
    }
    let limit = parse_size_bytes(size, unit)?;
    if out_dir.is_empty() {
        return Err("请填写输出目录（可用「选择目录…」指定）".into());
    }
    Ok((input, limit, PathBuf::from(out_dir)))
}

/// 确认框 kind=4 的处理：消费预检通过的计划并发布（M-07/M-11）。
pub(super) fn confirm_md_override(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    confirm_md_with(ui, state, |job| submit_md(out, job));
}

fn confirm_md_with(ui: &AppWindow, state: &RefCell<State>, submit: impl FnOnce(MdJob)) {
    if let Some(job) = resume_md_after_confirm(ui, state) {
        submit(job);
    }
}

fn resume_md_after_confirm(ui: &AppWindow, state: &RefCell<State>) -> Option<MdJob> {
    if ui.get_busy() || ui.get_confirm_kind() != 4 || !ui.get_acknowledge() {
        return None;
    }
    let mut state = state.borrow_mut();
    if state.close_after {
        return None;
    }
    let confirmation = state.md_pending.as_ref()?.clone();
    let prepared = confirmation.take_prepared()?;
    let output = match &prepared {
        MdPrepared::Merge { output, .. } => output,
        MdPrepared::Split { out_dir, .. } => out_dir,
    };
    super::wiring::revoke_plan_for_write(ui, &mut state, output);
    confirmation.log_decision("overwrite_confirmed");
    let control = Arc::new(Control::default());
    control.set_planned(u64::try_from(prepared.total()).unwrap_or(u64::MAX));
    state.control = Some(Arc::clone(&control));
    state.runtime = RuntimeMode::Md;
    drop(state);
    ui.set_runtime_tool(PageKey::Md);
    ui.set_busy(true);
    ui.set_paused(false);
    ui.set_acknowledge(false);
    ui.set_status("已确认覆盖：正在写入输出".into());
    Some(MdJob { work: MdWork::Overwrite(prepared), confirmation, control })
}

/// 返回检查或关闭窗口时丢弃未获授权的写入计划，并记录决定。
pub(super) fn decline_md_override(ui: &AppWindow, state: &RefCell<State>) {
    let mut state = state.borrow_mut();
    if state.control.is_some() || ui.get_confirm_kind() != 4 {
        return;
    }
    if let Some(confirmation) = state.md_pending.take() {
        confirmation.log_decision("overwrite_declined");
        let status = "MD 整理已取消；未写入输出";
        super::push_event_log(&mut state.logs, status.to_owned());
        ui.set_status(status.into());
        ui.set_log_text(super::log_panel_text(&state.logs).into());
    }
}

/// 把 Git 共享进度的 state/stage 两个字段统一置「失败」（G-13 界面可见终态）。
/// panic 收尾传 clear_poison=true（锁可能已中毒，先释放守卫再清毒）；启动预检
/// 失败传 false，只覆盖字段值。两处终态字符串内容一致。
fn mark_git_shared_failed(shared: &GitShared, clear_poison: bool) {
    for field in [&shared.state, &shared.stage] {
        let mut value = field
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if clear_poison {
            value.clear();
            value.push_str("失败");
            drop(value);
            field.clear_poison();
        } else {
            *value = "失败".into();
        }
    }
}

/// Git 后台线程骨架（与 spawn_md_worker 并列）：body 产出终态文本，`Ok` 转
/// [`Event::GitDone`]，`Err` 表示启动预检失败转 [`Event::Failed`]；panic 以固定
/// 文案转 GitDone 并把 shared.state/stage 置失败（panic payload 可能含凭据，只
/// 交付固定文案）。operation_span("gui_worker", "git_task") 与最终投递口径不变。
fn submit_git(out: &EventSender, job: GitJob) {
    let out = out.clone();
    let _ = spawn_git_worker(
        job,
        move |event| {
            let _ = out.send(event);
        },
        git_tools::find_git,
        |git, job, log, status| {
            git_tools::run(
                git,
                &job.repo,
                &job.control,
                &job.shared,
                log,
                status,
                BACKOFF_UNIT,
            )
        },
    );
}

fn spawn_git_worker(
    job: GitJob,
    publish: impl Fn(Event) + Send + 'static,
    find_git: impl FnOnce() -> anyhow::Result<PathBuf> + Send + 'static,
    run: impl FnOnce(&Path, &GitJob, &dyn Fn(&str), &dyn Fn(&str)) -> String + Send + 'static,
) -> JoinHandle<()> {
    let parent = tracing::Span::current();
    thread::spawn(move || {
        let _parent = parent.enter();
        job.run(publish, find_git, run);
    })
}

struct GitJob {
    repo: PathBuf,
    control: Arc<Control>,
    shared: Arc<GitShared>,
}

impl GitJob {
    fn run(
        self,
        publish: impl Fn(Event),
        find_git: impl FnOnce() -> anyhow::Result<PathBuf>,
        run: impl FnOnce(&Path, &Self, &dyn Fn(&str), &dyn Fn(&str)) -> String,
    ) {
        let span = jchtools_foundation::logging::operation_span("gui_worker", "git_task");
        let _entered = span.enter();
        let event = git_worker_event(&self.shared, || {
            git_preflight(&self.repo, &self.control, &self.shared, find_git, |git| {
                run(
                    git,
                    &self,
                    &|text| publish(Event::Log(text.to_string())),
                    &|text| publish(Event::Status(text.to_string())),
                )
            })
        });
        publish(event);
    }
}

fn git_worker_event(shared: &GitShared, body: impl FnOnce() -> Result<String, String>) -> Event {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(Ok(text)) => Event::GitDone(text),
        Ok(Err(text)) => Event::Failed(text),
        Err(_) => {
            // panic payload 可能含凭据；只交付固定文案与本任务的专属终态。
            mark_git_shared_failed(shared, true);
            Event::GitDone("Git 后台任务意外退出；请检查仓库后重试".to_string())
        }
    }
}

fn git_preflight(
    repo: &Path,
    control: &Control,
    shared: &GitShared,
    find_git: impl FnOnce() -> anyhow::Result<PathBuf>,
    run: impl FnOnce(&Path) -> String,
) -> Result<String, String> {
    if control.is_cancelled() {
        return Ok("Git 任务已取消".into());
    }
    if !repo.is_dir() {
        mark_git_shared_failed(shared, false);
        return Err(format!("Git 目录不存在或无法访问：{}", repo.display()));
    }
    let git = match find_git() {
        Ok(git) => git,
        Err(error) => {
            tracing::error!(
                event = "git_task_start_failed",
                stage = "find_git",
                error_type = "git_unavailable",
                "Git 程序不可用"
            );
            for field in [&shared.state, &shared.stage] {
                if let Ok(mut value) = field.lock() {
                    value.clear();
                    value.push_str("失败");
                }
            }
            return Ok(format!("无法启动 Git 任务：{error:#}"));
        }
    };
    Ok(run(&git))
}

/// 启动 Git 逐文件提交并推送任务（G-02~G-16）。
fn start_git(ui: &AppWindow, state: &RefCell<State>, exit_paused: bool) -> Option<GitJob> {
    if exit_paused || ui.get_busy() {
        return None;
    }
    let repo = PathBuf::from(ui.get_git_repo().as_str());
    if repo.as_os_str().is_empty() {
        ui.set_error_text("请先选择或输入 Git 项目目录".into());
        return None;
    }
    let control = reset_task_view(ui, state, RuntimeMode::Git);
    let shared = Arc::new(GitShared::new());
    {
        let mut s = state.borrow_mut();
        s.git_shared = Some(Arc::clone(&shared));
    }
    ui.set_notice_text("".into());
    ui.set_progress(-1.0);
    ui.set_progress_note("".into());
    ui.set_runtime_tool(PageKey::Git);
    ui.set_git_state("检查仓库".into());
    // 新任务预检期间不显示上一仓库的分支、文件与重试进度。
    ui.set_git_branch("".into());
    ui.set_git_upstream("".into());
    ui.set_git_current("".into());
    ui.set_git_stage("扫描".into());
    ui.set_git_retry(0);
    ui.set_git_retry_wait(0);
    ui.set_git_total(0);
    ui.set_git_done(0);
    ui.set_status("正在验证仓库（分支、upstream 与仓库状态）…".into());
    Some(GitJob {
        repo,
        control,
        shared,
    })
}

fn split_dialog_directory(entered: &Path, fallback: &Path) -> Option<PathBuf> {
    if entered.is_file() {
        entered.parent().map(Path::to_path_buf)
    } else if entered.is_dir() {
        Some(entered.to_path_buf())
    } else {
        fallback.is_dir().then(|| fallback.to_path_buf())
    }
}

fn select_md_page(ui: &AppWindow, page: i32) {
    if page == 0 || page == 1 {
        ui.set_md_subpage(page);
    }
}

fn split_size_error(value: SharedString, unit: i32) -> SharedString {
    parse_size_bytes(value.as_str(), unit)
        .err()
        .unwrap_or_default()
        .into()
}

fn pick_split_input(ui: &AppWindow, pick: impl FnOnce(Option<&Path>) -> Option<PathBuf>) {
    // U-07：文件选择从最近输入目录开始。
    let start = split_dialog_directory(
        Path::new(ui.get_md_split_file().as_str()),
        Path::new(ui.get_md_input_dir().as_str()),
    );
    if let Some(path) = super::logged_file_dialog(
        "选择要拆分的 Markdown 文件",
        start.as_deref(),
        || pick(start.as_deref()),
    ) {
        ui.set_md_split_file(path.display().to_string().into());
    }
}

#[derive(Clone, Copy)]
enum ToolDirectory {
    MergeInput,
    MergeOutput,
    SplitOutput,
    Repository,
}

fn choose_tool_directory(
    ui: &AppWindow,
    field: ToolDirectory,
    pick: impl FnOnce(&AppWindow, &'static str, &str, DirectoryChoice),
) {
    let (title, get, set): (_, fn(&AppWindow) -> SharedString, fn(&AppWindow, SharedString)) =
        match field {
            ToolDirectory::MergeInput => ("选择要合并的目录", AppWindow::get_md_input_dir, AppWindow::set_md_input_dir),
            ToolDirectory::MergeOutput => ("选择合并输出目录", AppWindow::get_md_output_dir, AppWindow::set_md_output_dir),
            ToolDirectory::SplitOutput => ("选择拆分输出目录", AppWindow::get_md_split_dir, AppWindow::set_md_split_dir),
            ToolDirectory::Repository => ("选择 Git 项目目录", AppWindow::get_git_repo, AppWindow::set_git_repo),
        };
    let original = get(ui);
    let page = ui.get_md_subpage();
    pick(ui, title, original.clone().as_str(), DirectoryChoice::new(
        move |ui| get(ui) == original && (matches!(field, ToolDirectory::Repository) || ui.get_md_subpage() == page),
        move |ui, path| set(ui, path.display().to_string().into()),
    ));
}

fn stop_git(ui: Option<&AppWindow>, state: &RefCell<State>) {
    let state = state.borrow();
    if state.runtime == RuntimeMode::Git {
        if let Some(control) = &state.control {
            control.cancel();
            if let Some(ui) = ui {
                ui.set_status("正在停止：等待当前 git 命令结束后不再继续；已成功推送的文件保持成功".into());
            }
        }
    }
}

/// MD 整理与 Git 工具的回调装配（M/G 分区；R-01 参数直接在页面提供）。
pub(super) fn wire_md_git(ui: &AppWindow, state: &Rc<RefCell<State>>, out: &EventSender) {
    let md_out = out.clone();
    let git_out = out.clone();
    wire_md_git_with(
        ui,
        state,
        pick_directory,
        open_split_file_dialog,
        super::exit_paused,
        move |job| submit_md(&md_out, job),
        move |job| submit_git(&git_out, job),
    );
}

fn open_split_file_dialog(start: Option<&Path>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new()
        .set_title("选择要拆分的 .md 文件")
        .add_filter("Markdown", &["md"]);
    if let Some(start) = start {
        dialog = dialog.set_directory(start);
    }
    dialog.pick_file()
}

fn wire_md_git_with(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    pick_folder: impl Fn(&AppWindow, &'static str, &str, DirectoryChoice) + Clone + 'static,
    pick_file: impl Fn(Option<&Path>) -> Option<PathBuf> + 'static,
    exit_paused: impl Fn() -> bool + Clone + 'static,
    submit_md: impl Fn(MdJob) + Clone + 'static,
    submit_git: impl Fn(GitJob) + 'static,
) {
    {
        let weak = ui.as_weak();
        ui.on_md_select_subpage(move |page| {
            if let Some(ui) = weak.upgrade() {
                select_md_page(&ui, page);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let pick_folder = pick_folder.clone();
        ui.on_md_choose_input(move || {
            if let Some(ui) = weak.upgrade() {
                choose_tool_directory(&ui, ToolDirectory::MergeInput, &pick_folder);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let pick_folder = pick_folder.clone();
        ui.on_md_choose_output(move || {
            if let Some(ui) = weak.upgrade() {
                choose_tool_directory(&ui, ToolDirectory::MergeOutput, &pick_folder);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let pick_folder = pick_folder.clone();
        ui.on_md_split_choose_dir(move || {
            if let Some(ui) = weak.upgrade() {
                choose_tool_directory(&ui, ToolDirectory::SplitOutput, &pick_folder);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_md_split_choose_file(move || {
            if let Some(ui) = weak.upgrade() {
                pick_split_input(&ui, &pick_file);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_git_choose_repo(move || {
            if let Some(ui) = weak.upgrade() {
                choose_tool_directory(&ui, ToolDirectory::Repository, &pick_folder);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let exit_paused = exit_paused.clone();
        let submit_md = submit_md.clone();
        ui.on_md_merge_start(move || {
            if let Some(ui) = weak.upgrade() {
                if let Some(job) = start_md(&ui, &state, exit_paused(), false) {
                    submit_md(job);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let exit_paused = exit_paused.clone();
        ui.on_md_split_start(move || {
            if let Some(ui) = weak.upgrade() {
                if let Some(job) = start_md(&ui, &state, exit_paused(), true) {
                    submit_md(job);
                }
            }
        });
    }
    // M-08：字段错误和启动校验复用同一精确字节换算，编辑大小/单位时立即更新。
    ui.on_md_split_size_error(split_size_error);
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_git_start(move || {
            if let Some(ui) = weak.upgrade() {
                if let Some(job) = start_git(&ui, &state, exit_paused()) {
                    submit_git(job);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_git_stop(move || {
            stop_git(weak.upgrade().as_ref(), &state);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::model_fixture::model;
    use super::*;
    use std::cell::Cell;
    use std::sync::mpsc;

    #[derive(Default)]
    struct PendingJobs {
        md: RefCell<Vec<MdJob>>,
        git: RefCell<Vec<GitJob>>,
    }

    fn wire_model(
        ui: &AppWindow,
        state: &Rc<RefCell<State>>,
        pick_folder: impl Fn(&AppWindow, &str, &str) -> Option<PathBuf> + Clone + 'static,
        pick_file: impl Fn(Option<&Path>) -> Option<PathBuf> + 'static,
        exit_paused: impl Fn() -> bool + Clone + 'static,
    ) -> Rc<PendingJobs> {
        let pending = Rc::new(PendingJobs::default());
        let md = pending.clone();
        let git = pending.clone();
        wire_md_git_with(
            ui,
            state,
            move |ui, title, entered, choice| {
                if let Some(path) = pick_folder(ui, title, entered) {
                    choice.commit(ui, path);
                }
            },
            pick_file,
            exit_paused,
            move |job| md.md.borrow_mut().push(job),
            move |job| git.git.borrow_mut().push(job),
        );
        pending
    }

    #[test]
    fn directory_selection_uses_current_fields_and_keeps_other_tools_untouched() {
        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        ui.set_md_input_dir("合并原目录".into());
        ui.set_md_output_dir("合并旧输出".into());
        ui.set_md_split_dir("拆分旧输出".into());
        ui.set_git_repo("旧仓库".into());
        let pick_split_directory = Rc::new(Cell::new(false));
        let select = pick_split_directory.clone();
        wire_model(
            &ui,
            &state,
            move |_, _, current| match current {
                "合并原目录" => Some("新合并目录".into()),
                "合并旧输出" => Some("新合并输出".into()),
                "拆分旧输出" if select.get() => Some("新拆分输出".into()),
                "旧仓库" => Some("新仓库".into()),
                _ => None,
            },
            |_| None,
            || false,
        );
        ui.invoke_md_choose_input();
        ui.invoke_md_choose_output();
        ui.invoke_md_split_choose_dir();
        assert_eq!(ui.get_md_split_dir().as_str(), "拆分旧输出");
        ui.invoke_git_choose_repo();
        pick_split_directory.set(true);
        ui.invoke_md_split_choose_dir();
        ui.invoke_git_choose_repo();
        assert_eq!(ui.get_md_input_dir().as_str(), "新合并目录");
        assert_eq!(ui.get_md_output_dir().as_str(), "新合并输出");
        assert_eq!(ui.get_md_split_dir().as_str(), "新拆分输出");
        assert_eq!(ui.get_git_repo().as_str(), "新仓库");
    }

    #[test]
    fn split_worker_rejects_unusable_output_without_touching_the_source() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("long.md");
        let output = root.path().join("not-a-directory");
        let content = "正文\n".repeat(200);
        std::fs::write(&source, &content).unwrap();
        std::fs::write(&output, "不可覆盖").unwrap();
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        ui.set_md_split_file(source.display().to_string().into());
        ui.set_md_split_dir(output.display().to_string().into());
        ui.set_md_split_size("0.5".into());

        let job = start_md(&ui, &state, false, true).unwrap();
        let (publish, events) = mpsc::channel();
        spawn_md_worker(job, move |event| publish.send(event).is_ok())
            .join()
            .unwrap();
        assert!(matches!(events.try_iter().last(), Some(Event::Failed(text))
            if text.contains("输出") || text.contains("分片")));
        assert_eq!(std::fs::read_to_string(source).unwrap(), content);
        assert_eq!(std::fs::read_to_string(output).unwrap(), "不可覆盖");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn md_worker_logs_overwrite_confirmation_as_expected_not_failed() {
        use super::super::tests::record_gui_logs;
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("merged.md");
        std::fs::write(root.path().join("source.md"), "新内容").unwrap();
        std::fs::write(&output, "旧内容").unwrap();
        let pending = |root: &Path| MdPending::Merge {
            root: root.into(),
            recursive: false,
            output: output.clone(),
        };
        let (publish, messages) = mpsc::channel();
        let (confirmation, records) = record_gui_logs(|| {
            let confirmation = MdConfirmation::new(false);
            MdJob::preparing(pending(root.path()), confirmation.clone(), Arc::new(Control::default()))
                .run(|event| publish.send(event).is_ok());
            confirmation
        });
        assert!(matches!(
            messages.try_iter().last(),
            Some(Event::MdNeedsConfirm(_))
        ));
        assert!(records
            .iter()
            .any(|record| record.level == tracing::Level::INFO
                && record.fields.get("outcome").is_some_and(|value| value == "confirmation_required")
                && record.fields.get("detail").is_some_and(|value| value.contains("merged.md"))));
        assert!(records
            .iter()
            .all(|record| record.level != tracing::Level::ERROR));
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "旧内容");

        drop(messages);
        let (_, records) = record_gui_logs(|| {
            confirmation.log_decision("overwrite_confirmed");
            let job = MdJob {
                work: MdWork::Overwrite(confirmation.take_prepared().unwrap()),
                confirmation,
                control: Arc::new(Control::default()),
            };
            job.run(|event| publish.send(event).is_ok());
        });
        assert!(std::fs::read_to_string(&output).unwrap().contains("新内容"));
        assert!(records
            .iter()
            .any(|record| record.level == tracing::Level::WARN
                && record
                    .fields
                    .get("error_type")
                    .is_some_and(|value| value == "gui_closed")));
        assert!(records
            .iter()
            .any(|record| record.level == tracing::Level::INFO
                && record
                    .fields
                    .get("outcome")
                    .is_some_and(|value| value == "completed")));

        let (publish, messages) = mpsc::channel();
        let (_, records) = record_gui_logs(|| {
            MdJob::preparing(
                pending(&root.path().join("missing")),
                MdConfirmation::new(false),
                Arc::new(Control::default()),
            ).run(|event| publish.send(event).is_ok());
        });
        assert!(matches!(messages.try_iter().last(), Some(Event::Failed(_))));
        assert!(records
            .iter()
            .any(|record| record.level == tracing::Level::ERROR
                && record
                    .fields
                    .get("event")
                    .is_some_and(|value| value == "gui_worker_failed")));
    }

    #[test]
    fn stop_without_a_live_view_still_prevents_background_git_work() {
        let root = tempfile::tempdir().unwrap();
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        ui.set_git_repo(root.path().display().to_string().into());
        let job = start_git(&ui, &state, false).unwrap();
        stop_git(None, &state);
        let (publish, events) = mpsc::channel();
        spawn_git_worker(
            job,
            move |event| publish.send(event).unwrap(),
            || panic!("取消的任务不查找 git.exe"),
            |_, _, _, _| panic!("取消的任务不执行 Git"),
        )
        .join()
        .unwrap();
        assert!(
            matches!(events.try_recv().unwrap(), Event::GitDone(text) if text == "Git 任务已取消")
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn merge_output_under_plan_revokes_execution_before_worker_runs() {
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        state.borrow_mut().task = Some("plan".into());
        ui.set_organizer_directory_draft("reports".into());
        ui.set_md_input_dir("sources".into());
        ui.set_md_output_dir("reports/A".into());
        ui.set_md_output_name("report.md".into());
        ui.set_ready(true);
        ui.set_plan_editable(true);
        let _job = start_md(&ui, &state, false, false).unwrap();
        assert!(!ui.get_ready() && !ui.get_plan_editable());
        assert!(!super::super::ui_state::organizer_plan_matches_draft(&state.borrow()));
    }

    #[test]
    fn merge_flow_rejects_invalid_input_and_consumes_overwrite_confirmation_once() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.md");
        let output = temp.path().join("merged.md");
        std::fs::write(&source, "原文").unwrap();
        std::fs::write(&output, "旧输出").unwrap();

        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let pending = wire_model(&ui, &state, |_, _, _| None, |_| None, || false);
        ui.set_md_input_dir("".into());
        ui.invoke_md_merge_start();
        assert!(ui.get_error_text().contains("要合并的目录"));
        assert!(!ui.get_busy());
        assert!(pending.md.borrow().is_empty());
        confirm_md_with(&ui, &state, |job| pending.md.borrow_mut().push(job));
        assert!(pending.md.borrow().is_empty());

        ui.set_md_input_dir(temp.path().display().to_string().into());
        ui.set_md_output_dir(temp.path().display().to_string().into());
        ui.set_md_output_name("merged".into());
        ui.set_log_text("旧任务日志".into());
        ui.invoke_md_merge_start();
        let job = pending.md.borrow_mut().pop().unwrap();
        assert!(ui.get_busy() && ui.get_error_text().is_empty());
        assert!(ui.get_log_text().is_empty());
        assert!(ui.get_status().contains("原文件不会被改动"));
        ui.invoke_md_merge_start();
        assert!(pending.md.borrow().is_empty());

        let (publish, events) = mpsc::channel();
        let tx = publish.clone();
        spawn_md_worker(job, move |event| tx.send(event).is_ok())
            .join()
            .unwrap();
        assert!(matches!(
            events.try_iter().last(),
            Some(Event::MdNeedsConfirm(_))
        ));
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "旧输出");

        ui.set_confirm_kind(4);
        ui.set_paused(true);
        ui.set_acknowledge(true);
        // 忙态被转换等其他任务占用时，迟到的确认回调不能启动第二个 worker。
        confirm_md_with(&ui, &state, |job| pending.md.borrow_mut().push(job));
        assert!(pending.md.borrow().is_empty());

        ui.set_busy(false);
        state.borrow_mut().close_after = true;
        confirm_md_with(&ui, &state, |job| pending.md.borrow_mut().push(job));
        assert!(pending.md.borrow().is_empty());
        assert!(state.borrow().close_after);
        state.borrow_mut().close_after = false;
        state.borrow_mut().control = None;
        confirm_md_with(&ui, &state, |job| pending.md.borrow_mut().push(job));
        let overwrite = pending.md.borrow_mut().pop().unwrap();
        assert!(ui.get_busy() && !ui.get_paused() && !ui.get_acknowledge());
        assert!(ui.get_status().contains("正在写入输出"));
        confirm_md_with(&ui, &state, |job| pending.md.borrow_mut().push(job));
        assert!(pending.md.borrow().is_empty());

        spawn_md_worker(overwrite, move |event| publish.send(event).is_ok())
            .join()
            .unwrap();
        assert!(
            matches!(events.try_iter().last(), Some(Event::MdDone(text)) if text.contains("1 个文件"))
        );
        assert!(std::fs::read_to_string(output).unwrap().contains("原文"));
        assert_eq!(std::fs::read_to_string(source).unwrap(), "原文");
    }

    #[test]
    fn returning_for_review_consumes_conflict_and_keeps_existing_output() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("merged.md");
        std::fs::write(temp.path().join("a.md"), "原文").unwrap();
        std::fs::write(&output, "旧产物").unwrap();
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        ui.set_md_input_dir(temp.path().display().to_string().into());
        ui.set_md_output_dir(temp.path().display().to_string().into());
        ui.set_md_output_name("merged".into());
        let job = start_md(&ui, &state, false, false).unwrap();
        job.run(|event| {
            if let Event::MdNeedsConfirm(_) = event {
                state.borrow_mut().control = None;
                ui.set_busy(false);
                ui.set_confirm_kind(4);
            }
            true
        });
        decline_md_override(&ui, &state);
        assert!(ui.get_status().contains("已取消") && ui.get_status().contains("未写入"));
        ui.set_acknowledge(true);
        assert!(resume_md_after_confirm(&ui, &state).is_none());
        assert_eq!(std::fs::read_to_string(output).unwrap(), "旧产物");
    }

    #[test]
    fn split_form_preserves_its_selection_when_picker_is_cancelled() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("old.md");
        let new = root.path().join("selected.md");
        std::fs::write(&old, "旧输入").unwrap();
        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let pick = Rc::new(Cell::new(false));
        let select = pick.clone();
        let expected = root.path().to_path_buf();
        let chosen = new.clone();
        let pending = wire_model(
            &ui,
            &state,
            |_, _, _| None,
            move |start| {
                (start == Some(expected.as_path()) && select.get()).then(|| chosen.clone())
            },
            || false,
        );
        ui.set_md_split_file(old.display().to_string().into());
        ui.set_md_split_size("0.1".into());
        ui.set_md_split_unit(0);
        ui.set_md_split_dir(root.path().display().to_string().into());
        ui.invoke_md_split_choose_file();
        assert_eq!(Path::new(ui.get_md_split_file().as_str()), old);
        pick.set(true);
        ui.invoke_md_split_choose_file();
        assert_eq!(Path::new(ui.get_md_split_file().as_str()), new);

        ui.invoke_md_select_subpage(1);
        ui.invoke_md_select_subpage(3);
        assert_eq!(ui.get_md_subpage(), 1);
        ui.invoke_md_select_subpage(0);
        assert_eq!(ui.get_md_subpage(), 0);

        ui.invoke_md_split_start();
        assert!(pending.md.borrow().is_empty());
        let field_error =
            ui.invoke_md_split_size_error(ui.get_md_split_size(), ui.get_md_split_unit());
        assert!(field_error.contains("整数字节"));
        assert_eq!(ui.get_error_text(), field_error);
        assert!(!ui.get_busy());
        ui.set_md_split_size("0.5".into());
        ui.invoke_md_split_start();
        let job = pending.md.borrow_mut().pop().unwrap();
        assert!(ui.get_status().contains("512 字节"));
        assert!(ui
            .invoke_md_split_size_error(ui.get_md_split_size(), ui.get_md_split_unit())
            .is_empty());
        assert!(
            matches!(job.work, MdWork::Prepare(MdPending::Split { input, limit: 512, .. }) if input == new)
        );
    }

    #[test]
    fn new_git_launch_erases_previous_repository_details_and_blocks_late_md_overwrite() {
        let root = tempfile::tempdir().unwrap();
        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let paused = Rc::new(Cell::new(true));
        let exit = paused.clone();
        let pending = wire_model(&ui, &state, |_, _, _| None, |_| None, move || exit.get());
        ui.set_git_repo("".into());
        ui.invoke_git_start();
        assert!(ui.get_error_text().is_empty());
        paused.set(false);
        ui.invoke_git_start();
        assert!(ui.get_error_text().contains("Git 项目目录"));
        assert!(pending.git.borrow().is_empty());

        ui.set_git_repo(root.path().display().to_string().into());
        ui.set_git_branch("old-branch".into());
        ui.set_git_upstream("old/upstream".into());
        ui.set_git_current("other.txt".into());
        ui.set_git_stage("推送".into());
        ui.set_git_retry(2);
        ui.set_git_retry_wait(10);
        ui.set_git_total(3);
        ui.set_git_done(2);
        let output = root.path().join("merged.md");
        std::fs::write(root.path().join("a.md"), "原文").unwrap();
        std::fs::write(&output, "旧输出").unwrap();
        let confirmation = MdConfirmation::new(false);
        MdJob::preparing(
            MdPending::Merge { root: root.path().into(), recursive: false, output },
            confirmation.clone(),
            Arc::new(Control::default()),
        ).run(|_| true);
        state.borrow_mut().md_pending = Some(confirmation);
        ui.invoke_git_start();
        let job = pending.git.borrow_mut().pop().unwrap();
        assert!(ui.get_busy());
        assert!(ui.get_git_branch().is_empty() && ui.get_git_upstream().is_empty());
        assert!(ui.get_git_current().is_empty());
        assert_eq!(ui.get_git_state().as_str(), "检查仓库");
        assert_eq!(ui.get_git_stage().as_str(), "扫描");
        assert_eq!((ui.get_git_retry(), ui.get_git_retry_wait()), (0, 0));
        assert_eq!((ui.get_git_total(), ui.get_git_done()), (0, 0));
        ui.set_confirm_kind(4);
        ui.set_acknowledge(true);
        confirm_md_with(&ui, &state, |job| pending.md.borrow_mut().push(job));
        assert!(pending.md.borrow().is_empty());

        let (publish, receiver) = mpsc::channel();
        spawn_git_worker(
            job,
            move |event| publish.send(event).unwrap(),
            || Ok("git.exe".into()),
            |_, _, log, status| {
                log("已忽略目录");
                status("本地提交未推送");
                "推送失败；本地提交已保留".into()
            },
        )
        .join()
        .unwrap();
        let events: Vec<_> = receiver.try_iter().collect();
        assert!(
            matches!(events.as_slice(), [Event::Log(log), Event::Status(status), Event::GitDone(done)]
            if log == "已忽略目录" && status == "本地提交未推送" && done.contains("已保留"))
        );
    }

    fn execute(pending: &MdPending, overwrite: bool, control: &Arc<Control>) -> Vec<Event> {
        let events = RefCell::new(Vec::new());
        let confirmation = MdConfirmation::new(matches!(pending, MdPending::Split { .. }));
        let publish = |event| {
            events.borrow_mut().push(event);
            true
        };
        if overwrite {
            let MdPreflight::Ready(work, _) = pending.clone().prepare(control, &|_| {}).unwrap() else {
                panic!("预检没有可写的输出");
            };
            MdJob {
                work: MdWork::Overwrite(work),
                confirmation,
                control: Arc::clone(control),
            }.run(publish);
        } else {
            MdJob::preparing(pending.clone(), confirmation, Arc::clone(control)).run(publish);
        }
        events.into_inner()
    }

    #[test]
    fn merge_conflict_does_not_write_and_confirmation_uses_the_sorted_sources() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.md");
        let output = dir.path().join("out.md");
        std::fs::write(&source, "初始正文").unwrap();
        std::fs::write(&output, "旧输出").unwrap();
        let pending = MdPending::Merge {
            root: dir.path().into(),
            recursive: true,
            output: output.clone(),
        };
        let control = Arc::new(Control::default());
        let confirmation = MdConfirmation::new(false);
        let events = RefCell::new(Vec::new());
        MdJob::preparing(pending, confirmation.clone(), Arc::clone(&control)).run(|event| {
            events.borrow_mut().push(event);
            true
        });
        assert!(matches!(events.borrow().last(), Some(Event::MdNeedsConfirm(text))
            if text.contains("不可恢复")));
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "旧输出");
        assert_eq!(control.completed.load(Ordering::Relaxed), 0);

        let progress_at_start = Cell::new(None);
        let events = RefCell::new(Vec::new());
        let work = MdWork::Overwrite(confirmation.take_prepared().unwrap());
        MdJob { work, confirmation, control: Arc::clone(&control) }.run(|event| {
            if matches!(&event, Event::Status(text) if text == "合并中：1 / 1 个文件") {
                progress_at_start.set(Some(control.completed.load(Ordering::Relaxed)));
            }
            events.borrow_mut().push(event);
            true
        });
        assert!(
            matches!(events.borrow().as_slice(), [Event::Status(_), Event::MdDone(done)]
                if done.contains("1 个文件"))
        );
        assert_eq!(progress_at_start.get(), Some(0));
        assert_eq!(control.planned(), Some(1));
        assert_eq!(control.completed.load(Ordering::Relaxed), 1);
        let text = std::fs::read_to_string(&output).unwrap();
        assert!(text.contains("初始正文"));
        assert!(!text.contains("旧输出"));
        assert_eq!(std::fs::read_to_string(source).unwrap(), "初始正文");
    }

    #[test]
    fn split_conflict_lists_examples_and_confirmed_output_reconstructs_source() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("doc.md");
        let out_dir = dir.path().join("parts");
        std::fs::create_dir(&out_dir).unwrap();
        let content = "# 一\n甲\n# 二\n乙\n".repeat(8);
        std::fs::write(&input, &content).unwrap();
        for i in 1..=4 {
            std::fs::write(out_dir.join(format!("doc_{i:03}.md")), "旧分片").unwrap();
        }
        let pending = MdPending::Split {
            input: input.clone(),
            limit: 20,
            out_dir: out_dir.clone(),
        };
        let control = Arc::new(Control::default());
        let confirmation = MdConfirmation::new(true);
        let events = RefCell::new(Vec::new());
        MdJob::preparing(pending, confirmation.clone(), Arc::clone(&control)).run(|event| {
            events.borrow_mut().push(event);
            true
        });
        assert!(matches!(events.borrow().last(), Some(Event::MdNeedsConfirm(text))
            if text.contains("4 个同名分片") && text.contains("doc_001.md") && !text.contains("doc_004.md")));
        assert_eq!(
            std::fs::read_to_string(out_dir.join("doc_001.md")).unwrap(),
            "旧分片"
        );
        assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 4);

        let events = RefCell::new(Vec::new());
        let work = MdWork::Overwrite(confirmation.take_prepared().unwrap());
        MdJob { work, confirmation, control: Arc::clone(&control) }.run(|event| {
            events.borrow_mut().push(event);
            true
        });
        assert!(
            matches!(events.borrow().last(), Some(Event::MdDone(text)) if text.contains("不超过 20 字节"))
        );
        let count = std::fs::read_dir(&out_dir).unwrap().count();
        let joined = (1..=count)
            .map(|i| {
                let part = std::fs::read_to_string(out_dir.join(format!("doc_{i:03}.md"))).unwrap();
                assert!(part.len() <= 20);
                part
            })
            .collect::<Vec<_>>()
            .concat();
        assert_eq!(joined, content);
        assert_eq!(std::fs::read_to_string(input).unwrap(), content);
        assert_eq!(control.completed.load(Ordering::Relaxed), count as u64);
    }

    #[test]
    fn split_failed_publish_reports_exactly_the_already_published_parts() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("doc.md");
        let limit = 4;
        std::fs::write(&input, "abcdefghijkl").unwrap();
        std::fs::create_dir(dir.path().join("doc_002.md")).unwrap();
        let pending = MdPending::Split {
            input: input.clone(),
            limit,
            out_dir: dir.path().into(),
        };
        let control = Arc::new(Control::default());
        let events = execute(&pending, true, &control);
        assert!(matches!(events.last(), Some(Event::Failed(text))
            if text.contains("本次已写入 1 片") && text.contains("doc_002.md")));
        assert_eq!(std::fs::read_to_string(dir.path().join("doc_001.md")).unwrap(), "abcd");
        assert!(!dir.path().join("doc_003.md").exists());
        assert_eq!(std::fs::read_to_string(input).unwrap(), "abcdefghijkl");
    }

    #[test]
    fn confirmed_merge_does_not_replace_a_directory_with_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.md");
        std::fs::create_dir(&output).unwrap();
        let marker = output.join("marker.txt");
        std::fs::write(&marker, "不要删除").unwrap();
        std::fs::write(dir.path().join("a.md"), "正文").unwrap();
        let pending = MdPending::Merge {
            root: dir.path().into(),
            recursive: false,
            output: output.clone(),
        };
        let control = Arc::new(Control::default());
        assert!(matches!(
            execute(&pending, true, &control).last(),
            Some(Event::Failed(_))
        ));
        assert!(output.is_dir());
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "不要删除");
    }

    #[test]
    fn md_no_input_cancelled_and_failed_are_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("a.md"), "# 子目录").unwrap();
        let output = root.join("out.md");
        let merge = MdPending::Merge {
            root: root.into(),
            recursive: false,
            output: output.clone(),
        };
        let input = root.join("empty.md");
        let split = MdPending::Split {
            input: input.clone(),
            limit: 20,
            out_dir: root.into(),
        };
        let control = Arc::new(Control::default());
        let events = execute(&merge, false, &control);
        assert!(matches!(&events[0], Event::Log(text) if text.contains("不递归")));
        assert!(
            matches!(events.last(), Some(Event::MdDone(text)) if text.contains("没有 .md 文件"))
        );
        assert!(matches!(
            execute(&split, false, &control).last(),
            Some(Event::Failed(_))
        ));
        std::fs::write(&input, "").unwrap();
        assert!(
            matches!(execute(&split, false, &control).last(), Some(Event::MdDone(text))
            if text.contains("输入文件为空"))
        );
        assert!(!output.exists());
        assert!(!root.join("empty_001.md").exists());
        control.cancel();
        for pending in [&merge, &split] {
            assert!(
                matches!(execute(pending, false, &control).as_slice(), [Event::MdDone(text)]
                if text.contains("已取消；未写入"))
            );
        }

        execute_md_worker(
            &MdConfirmation::new(false),
            &control,
            || panic!("内部故障详情"),
            |event| {
                assert!(
                    matches!(event, Event::Failed(text) if text.contains("意外退出") && !text.contains("内部故障详情"))
                );
                false
            },
        );
    }

    #[test]
    fn git_start_cancellation_and_missing_dependencies_never_run_git() {
        let dir = tempfile::tempdir().unwrap();
        let control = Control::default();
        let shared = GitShared::new();
        let probe = std::cell::Cell::new(false);
        let find = || {
            probe.set(true);
            Err(anyhow::anyhow!("本机没有 Git"))
        };
        let run = |_: &Path| -> String { panic!("不应执行 Git") };
        let missing = dir.path().join("missing");
        let failed = git_worker_event(&shared, || {
            git_preflight(&missing, &control, &shared, find, run)
        });
        assert!(matches!(failed, Event::Failed(text) if text.contains("目录不存在")));
        assert!(!probe.get());
        assert_eq!(&*shared.state.lock().unwrap(), "失败");
        assert_eq!(&*shared.stage.lock().unwrap(), "失败");
        let done = git_worker_event(&shared, || {
            git_preflight(dir.path(), &control, &shared, find, run)
        });
        assert!(
            matches!(done, Event::GitDone(text) if text.contains("无法启动") && text.contains("本机没有 Git"))
        );
        assert!(probe.replace(false));
        control.cancel();
        let stopped = git_worker_event(&shared, || {
            git_preflight(dir.path(), &control, &shared, find, run)
        });
        assert!(matches!(stopped, Event::GitDone(text) if text.contains("已取消")));
        assert!(!probe.get());
    }

    #[test]
    fn git_worker_recovers_poisoned_status_without_disclosing_panic() {
        let shared = GitShared::new();
        let event = git_worker_event(&shared, || {
            let _state = shared.state.lock().unwrap();
            let _stage = shared.stage.lock().unwrap();
            panic!("内部故障详情");
        });
        assert!(
            matches!(event, Event::GitDone(text) if text.contains("意外退出") && !text.contains("内部故障详情"))
        );
        assert_eq!(&*shared.state.lock().unwrap(), "失败");
        assert_eq!(&*shared.stage.lock().unwrap(), "失败");
    }

    #[test]
    fn split_dialog_prefers_current_file_parent_before_merge_directory() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("nested");
        std::fs::create_dir(&directory).unwrap();
        let input = directory.join("file.md");
        std::fs::write(&input, "正文").unwrap();
        assert_eq!(
            split_dialog_directory(&input, root.path()),
            Some(directory.clone())
        );
        assert_eq!(
            split_dialog_directory(&directory, root.path()),
            Some(directory)
        );
        let missing = root.path().join("missing");
        assert_eq!(
            split_dialog_directory(&missing, root.path()).as_deref(),
            Some(root.path())
        );
        assert!(split_dialog_directory(&missing, &input).is_none());
    }

    #[test]
    fn git_stop_only_cancels_git_and_leaves_conversion_and_md_alone() {
        use std::sync::atomic::AtomicBool;
        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        wire_model(&ui, &state, |_, _, _| None, |_| None, || false);
        let shared = Arc::new(Control::default());
        let convert = Arc::new(AtomicBool::new(false));
        let init = Arc::new(AtomicBool::new(false));
        {
            let mut state = state.borrow_mut();
            state.control = Some(Arc::clone(&shared));
            state.runtime = RuntimeMode::Md;
            state.convert_cancel = Some(Arc::clone(&convert));
            state.convert_init_cancel = Some(Arc::clone(&init));
        }
        ui.set_status("MD 正在工作".into());
        ui.invoke_git_stop();
        assert_eq!(ui.get_status().as_str(), "MD 正在工作");
        assert!(!shared.is_cancelled());
        assert!(!convert.load(Ordering::Acquire));
        assert!(!init.load(Ordering::Acquire));

        let git = Arc::new(Control::default());
        state.borrow_mut().control = Some(Arc::clone(&git));
        state.borrow_mut().runtime = RuntimeMode::Git;
        ui.invoke_git_stop();
        assert!(ui.get_status().contains("已成功推送的文件保持成功"));
        assert!(git.is_cancelled());

        state.borrow_mut().control = None;
        state.borrow_mut().runtime = RuntimeMode::MarkdownConverter;
        ui.set_status("转换进行中".into());
        ui.invoke_git_stop();
        assert_eq!(ui.get_status().as_str(), "转换进行中");
        assert!(!convert.load(Ordering::Acquire));
        assert!(!init.load(Ordering::Acquire));
        state.borrow_mut().convert_cancel = None;
        ui.invoke_git_stop();
        assert!(!init.load(Ordering::Acquire));
    }

    #[test]
    fn md_parameters_reject_incomplete_forms_before_running_tasks() {
        assert!(
            matches!(merge_input("", "result", "output", false), Err(text) if text.contains("要合并的目录"))
        );
        assert!(matches!(
            merge_input("input", "../result", "output", false),
            Err(_)
        ));
        assert!(
            matches!(merge_input("input", "result", "", false), Err(text) if text.contains("输出目录"))
        );
        assert!(matches!(merge_input("input", "result", "output", true),
            Ok(MdPending::Merge { recursive: true, output, .. }) if output == Path::new("output").join("result.md")));
        assert!(matches!(split_input("", "1", 0, "output"), Err(text) if text.contains("要拆分")));
        assert!(
            matches!(split_input("a.txt", "1", 0, "output"), Err(text) if text.contains("只接受"))
        );
        assert!(matches!(split_input("a.md", "0", 0, "output"), Err(_)));
        assert!(matches!(split_input("a.md", "1", 0, ""), Err(text) if text.contains("输出目录")));
        assert!(split_input("a.MD", "1", 0, "output").is_ok());
    }
}
