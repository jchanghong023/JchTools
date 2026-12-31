//! 目录整理/递归解压任务启动与输入解析、目录选择对话框（自 gui.rs 拆分）。
use super::fail_list::notify_extract_task;
use super::rules::validate_tool_config;
use super::ui_pump::PumpView;
use super::ComponentHandle;
use super::{
    control, count_selected_pending, extract_engine, invalid_number_error, mpsc, organizer_engine,
    reset_fail_list, AppWindow, Arc, Config, Context, Control, Event, EventSender, FailChannelMsg,
    Instant, Path, PathBuf, Rc, RefCell, Result, RuntimeMode, State, Tool,
};
use jchtools_file_core::{control::TaskCancelled, task::TaskResult};

struct TaskEvents<D> {
    live: control::EventSender,
    finish: D,
}

fn task_events(out: &EventSender) -> TaskEvents<impl FnOnce(Event) -> bool + Send + 'static> {
    let live = out.channel();
    let out = out.clone();
    TaskEvents {
        live,
        finish: move |event| out.send(event).is_ok(),
    }
}

/// 引擎侧后台线程公共骨架：body 产出终态事件；panic 以固定文案转
/// [`Event::Failed`]，引擎错误转 `{error:#}` 文本。发送失败静默放弃
/// （界面事件循环已退出时无处投递）。清点等事件形状不同的站点不适用本骨架。
fn spawn_event_worker(
    events: TaskEvents<impl FnOnce(Event) -> bool + Send + 'static>,
    control: Arc<Control>,
    panic_text: &'static str,
    body: impl FnOnce(Context) -> Result<Event> + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let parent = tracing::Span::current();
    let context = Context {
        control,
        events: Some(events.live),
    };
    std::thread::spawn(move || {
        let _parent = parent.enter();
        run_event_worker(panic_text, || body(context), events.finish);
    })
}

fn run_event_worker(
    panic_text: &str,
    body: impl FnOnce() -> Result<Event>,
    deliver: impl FnOnce(Event) -> bool,
) {
    let span = jchtools_foundation::logging::operation_span("gui_worker", "engine_task");
    let _entered = span.enter();
    let started = Instant::now();
    tracing::debug!(event = "gui_worker_started", "后台任务开始");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    let event = match result {
        Ok(Ok(event)) => event,
        Ok(Err(error)) if error.is::<TaskCancelled>() => Event::Cancelled(format!("{error:#}")),
        Ok(Err(error)) => Event::Failed(format!("{error:#}")),
        Err(_) => Event::Failed(panic_text.to_string()),
    };
    if matches!(&event, Event::Cancelled(_) | Event::ExtractStopped { cancelled: true, .. }) {
        tracing::info!(
            event = "gui_worker_cancelled",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "后台任务已取消"
        );
    } else if matches!(&event, Event::Failed(_) | Event::ExtractStopped { .. }) {
        tracing::error!(
            event = "gui_worker_failed",
            stage = "task",
            error_type = "worker_result",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "后台任务失败"
        );
    } else {
        tracing::debug!(
            event = "gui_worker_completed",
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            "后台任务结果已生成"
        );
    }
    if !deliver(event) {
        tracing::warn!(
            event = "gui_worker_delivery_failed",
            stage = "event_send",
            error_type = "gui_closed",
            "后台结果无法投递到已关闭界面"
        );
    }
}

/// 任务启动样板：新建 Control、复位当前工具的共享日志，
/// 记录起算时间与运行口径，并把忙碌态上屏（busy/paused/错误/日志四项清态）。
/// progress/note 复位与 notice 清理等并非五处共有，仍由各站点自留。
pub(super) fn begin_task_run(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    runtime: RuntimeMode,
) -> Arc<Control> {
    let control = reset_task_run(&mut state.borrow_mut(), runtime);
    ui.set_runtime_tool(super::registry::page_key(super::wiring::runtime_tool(runtime)));
    ui.set_busy(true);
    ui.set_paused(false);
    ui.set_error_text("".into());
    ui.set_log_text("".into());
    control
}

pub(super) fn reset_task_run(state: &mut State, runtime: RuntimeMode) -> Arc<Control> {
    let control = Arc::new(Control::default());
    state.control = Some(Arc::clone(&control));
    state.logs.clear();
    super::wiring::forget_file_terminal(state, runtime);
    state.started = Instant::now();
    state.runtime = runtime;
    control
}

enum OrganizerJob {
    Analyze(PathBuf, Config),
    Apply(PathBuf),
}

fn organizer_preflight(
    state: &State,
    apply: bool,
    ready: bool,
    directory: &str,
) -> Result<OrganizerJob> {
    if state.pending_selection != 0 || state.plan_recompute_inflight != 0 {
        anyhow::bail!("计划勾选或依赖重算仍在进行，请稍后再试");
    }
    if apply && !super::ui_state::organizer_plan_matches_draft(state) {
        anyhow::bail!("整理范围或规则已改变，请重新分析后再执行");
    }
    if apply && state.plan_recompute_failed {
        anyhow::bail!("计划依赖重算失败，请重新分析后再执行");
    }
    if apply && (state.plan_page_pending || !ready) {
        anyhow::bail!("请等待更新后的计划显示完成，再确认执行");
    }
    if let Some(error) = invalid_number_error(state, state.tool) {
        anyhow::bail!("{error}");
    }
    if let Err(error) = validate_tool_config(&state.config, state.tool) {
        tracing::error!(event = "file_task_preflight_failed", tool = if matches!(state.tool, Tool::Organizer) { "directory_organizer" } else { "recursive_extract" }, stage = "validate_configuration", apply, task_started = false, reason = %error, "文件任务配置无效，未开始");
        return Err(error);
    }
    if apply {
        let task = state
            .task
            .clone()
            .ok_or_else(|| anyhow::anyhow!("还没有可以执行的计划"))?;
        Ok(OrganizerJob::Apply(task))
    } else {
        Ok(OrganizerJob::Analyze(
            directory.into(),
            state.config.clone(),
        ))
    }
}

fn reset_organizer_progress(state: &mut State, apply: bool) {
    state.plan_recompute_inflight = 0;
    // 重算失败属于旧任务库；只有新分析结果接管时才可解除。
    state.plan_page_pending = true;
    state.readiness_status_pending.set(false);
    state.page = 0;
    state.page_starts = vec![0];
    state.applying = apply;
    state.extracting = false;
}

fn run_organizer_job(
    job: OrganizerJob,
    context: Context,
    prepare: impl FnOnce(&Path, Config, Context) -> Result<TaskResult>,
    apply: impl FnOnce(&Path, Context) -> Result<TaskResult>,
) -> Result<Event> {
    // 工作线程取得请求前可能已经取消，不必再查任务库或启动任何引擎。
    context.control.check_cancelled()?;
    match job {
        OrganizerJob::Apply(task_path) => {
            // 按已勾选的待执行项修正进度分母；计数失败时保留全量分母。
            if let Ok(n) = count_selected_pending(&task_path) {
                context.control.set_planned(n);
            }
            apply(&task_path, context).map(|result| Event::Done(result.directory, result.summary))
        }
        OrganizerJob::Analyze(directory, configuration) => {
            prepare(&directory, configuration, context)
                .map(|result| Event::Ready(result.directory, result.summary))
        }
    }
}

/// 仅在校验通过、运行状态已经上屏后生成；交给工作线程，不再读取界面数据。
pub(super) struct FileTaskLaunch(FileTaskWork);

enum FileTaskWork {
    Organizer(OrganizerJob, Arc<Control>),
    Extract(ExtractJob),
}

pub(super) fn start_task(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    paused_for_exit: bool,
    apply: bool,
    submit: impl FnOnce(FileTaskLaunch),
) {
    if let Some((job, control)) = prepare_organizer_start(ui, state, paused_for_exit, apply) {
        submit(FileTaskLaunch(FileTaskWork::Organizer(job, control)));
    }
}

/// 解压只需一次确认；进度与失败列表单独运行，不经过整理计划审核。
pub(super) fn start_extract(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    paused_for_exit: bool,
    submit: impl FnOnce(FileTaskLaunch),
) {
    if let Some(job) = prepare_extract_start(ui, state, paused_for_exit) {
        submit(FileTaskLaunch(FileTaskWork::Extract(job)));
    }
}

type ExtractRunner = fn(&Path, Config, Context, &dyn Fn(&Path)) -> Result<TaskResult>;

struct FileTaskIo {
    analyze: fn(&Path, Config, Context) -> Result<TaskResult>,
    apply: fn(&Path, Context) -> Result<TaskResult>,
    extract: ExtractRunner,
}

const NATIVE_FILE_TASK_IO: FileTaskIo = FileTaskIo {
    analyze: organizer_engine::prepare,
    apply: organizer_engine::apply,
    extract: extract_engine::extract_run,
};

impl FileTaskLaunch {
    pub(super) fn spawn(self, out: &EventSender) {
        drop(self.spawn_with(task_events(out), NATIVE_FILE_TASK_IO));
    }

    fn spawn_with(
        self,
        events: TaskEvents<impl FnOnce(Event) -> bool + Send + 'static>,
        io: FileTaskIo,
    ) -> std::thread::JoinHandle<()> {
        match self.0 {
            FileTaskWork::Organizer(job, control) => {
                spawn_organizer_job(events, control, job, io.analyze, io.apply)
            }
            FileTaskWork::Extract(job) => spawn_extract_job(events, job, io.extract),
        }
    }
}

fn spawn_organizer_job(
    events: TaskEvents<impl FnOnce(Event) -> bool + Send + 'static>,
    control: Arc<Control>,
    job: OrganizerJob,
    prepare: impl FnOnce(&Path, Config, Context) -> Result<TaskResult> + Send + 'static,
    apply: impl FnOnce(&Path, Context) -> Result<TaskResult> + Send + 'static,
) -> std::thread::JoinHandle<()> {
    spawn_event_worker(
        events,
        control,
        "整理线程意外退出；未执行的步骤不会继续",
        move |context| run_organizer_job(job, context, prepare, apply),
    )
}

fn prepare_organizer_start(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    paused_for_exit: bool,
    apply: bool,
) -> Option<(OrganizerJob, Arc<Control>)> {
    if paused_for_exit || state.borrow().close_after || ui.get_busy() {
        return None;
    }
    let preflight = organizer_preflight(
        &state.borrow(),
        apply,
        ui.get_ready(),
        ui.get_directory().as_str(),
    );
    let job = match preflight {
        Ok(job) => job,
        Err(error) => {
            show_error(ui, format!("{error:#}"));
            return None;
        }
    };
    let control = begin_task_run(ui, state, RuntimeMode::Organizer);
    {
        let mut state = state.borrow_mut();
        if !apply {
            state.organizer_analysis_revision = state.organizer_draft_revision;
        }
        reset_organizer_progress(&mut state, apply);
    }
    // 先把运行态上屏，再让 worker 做磁盘工作：busy/状态文案必须早于任何等待 I/O 的操作
    // 画出来（H-02：点确认后界面立即有反馈，项目计数不再拖住首帧）。
    ui.set_ready(false);
    // 分析（新任务）清掉上一任务的提示；执行是同一任务的收尾阶段，必须保留分析期产生的
    // 提示（H-06 Git 目录处置结果等），否则用户在整个执行阶段都看不到该说明。
    if !apply {
        ui.set_notice_text(super::ui_state::scope_notice_for(&state.borrow().config, Tool::Organizer).unwrap_or_default().into());
    }
    ui.set_panel(2);
    ui.set_status(
        if apply {
            "正在执行已确认的整理计划"
        } else {
            "准备扫描与分析；分析阶段只读，不会改动任何文件"
        }
        .into(),
    );
    Some((job, control))
}

struct ExtractJob {
    directory: PathBuf,
    configuration: Config,
    control: Arc<Control>,
    generation: u64,
    fail_sender: mpsc::Sender<FailChannelMsg>,
}

fn spawn_extract_job(
    events: TaskEvents<impl FnOnce(Event) -> bool + Send + 'static>,
    job: ExtractJob,
    run: impl FnOnce(&Path, Config, Context, &dyn Fn(&Path)) -> Result<TaskResult> + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let ExtractJob {
        directory,
        configuration,
        control,
        generation,
        fail_sender,
    } = job;
    spawn_event_worker(
        events,
        control,
        "解压线程意外退出；未执行的步骤不会继续",
        move |context| {
            // 启动请求排队期间可能已经取消；不要再打开状态目录或建立任务库。
            let current_task = RefCell::new(None);
            let result = context.control.check_cancelled().and_then(|()| {
                run(&directory, configuration, context, &|path| {
                    *current_task.borrow_mut() = Some(path.to_path_buf());
                    notify_extract_task(path, generation, &fail_sender);
                })
            });
            Ok(match result {
                Ok(result) => Event::ExtractDone(result.directory, result.summary),
                Err(error) => {
                    let path = current_task.into_inner();
                    let summary = path.as_deref().and_then(|path| {
                        super::Database::open_existing(path).and_then(|db| db.summary()).ok()
                    });
                    Event::ExtractStopped {
                        path,
                        summary,
                        reason: format!("{error:#}"),
                        cancelled: error.is::<TaskCancelled>(),
                    }
                }
            })
        },
    )
}

fn prepare_extract_start(
    ui: &impl PumpView,
    state: &Rc<RefCell<State>>,
    paused_for_exit: bool,
) -> Option<ExtractJob> {
    if paused_for_exit || state.borrow().close_after || ui.get_busy() {
        return None;
    }
    let preflight = extract_preflight(&state.borrow());
    let configuration = match preflight {
        Ok(config) => config,
        Err(error) => {
            show_error(ui, format!("{error:#}"));
            return None;
        }
    };
    let directory = PathBuf::from(ui.get_directory().as_str());
    super::wiring::revoke_plan_for_write(ui, &mut state.borrow_mut(), &directory);
    let control = begin_task_run(ui, state, RuntimeMode::Extract);
    reset_extract_progress(&mut state.borrow_mut());
    ui.set_ready(false);
    ui.set_notice_text(super::ui_state::scope_notice_for(&configuration, Tool::Extract).unwrap_or_default().into());
    ui.set_panel(1);
    ui.set_quarantined_count(0);
    // U-10：清空上一任务的失败列表，并使在途分页结果过期。
    reset_fail_list(ui, &mut state.borrow_mut());
    // X-05/S-02：运行状态必须说明永久删除条件与保留条件。
    ui.set_status(
        "正在解压；完整成功解出的原压缩包及分卷会永久删除（不经回收站，不可恢复），失败、未完全解开或取消的包保留，无法完全解开的包移入「解压失败」并记录原因".into(),
    );
    let state = state.borrow();
    Some(ExtractJob {
        directory,
        configuration,
        control,
        generation: state.extract_generation,
        fail_sender: state.fail_sender.clone(),
    })
}

fn reset_extract_progress(state: &mut State) {
    state.applying = false;
    state.extracting = true;
    state.planned = 0;
}

fn extract_preflight(state: &State) -> Result<Config> {
    if let Some(error) = invalid_number_error(state, Tool::Extract) {
        anyhow::bail!("{error}");
    }
    if let Err(error) = state.config.validate_extract() {
        tracing::error!(event = "file_task_preflight_failed", tool = "recursive_extract", stage = "validate_configuration", task_started = false, reason = %error, "解压配置无效，未开始");
        return Err(error);
    }
    Ok(state.config.clone())
}

/// 「开始解压」确认框文案（X-02，S-02 的破坏性告知）：数量由后台清点（大目录不阻塞界面），
/// 清点完成前先给占位文案，事件到达后原位更新。文案固定说明去向、完整成功即永久删除原包及
/// 分卷（不可恢复）、失败/未完全解开/取消时保留、已有文件保留、冲突只为新文件自动改名且保持
/// 扩展名、失败包去向与原因可查；不提供删除方式或冲突策略选项。
pub(super) fn extract_confirm_text(count_text: &str, directory: &str) -> String {
    format!(
        "{count_text}
目标目录：{directory}
解压位置：各压缩包所在目录，包括本次解出的嵌套压缩包。

完整解开：全部成员写入后，永久删除该包及分卷，不经回收站、不可恢复。
未能解开：保留原包并尝试移入「解压失败」子目录，未移入的文件留在原处，原因见日志。
中途取消：处理期间可随时取消，取消的包一律保留。
同名文件：保留已有文件，只为新文件自动改文件名，扩展名与复合扩展名不变。"
    )
}

pub(super) fn show_error(ui: &impl PumpView, error: impl std::fmt::Display) {
    ui.set_error_text(error.to_string().into());
}

/// 目录选择起点策略；各页面传入自己的当前字段，不共享输入状态。
pub(super) fn directory_dialog_start(entered: &str) -> Option<PathBuf> {
    let entered = PathBuf::from(entered);
    entered.is_dir().then_some(entered)
}

pub(super) struct DirectoryChoice {
    current: Box<dyn Fn(&AppWindow) -> bool>,
    apply: Box<dyn FnOnce(&AppWindow, PathBuf)>,
}

impl DirectoryChoice {
    pub(super) fn new(
        current: impl Fn(&AppWindow) -> bool + 'static,
        apply: impl FnOnce(&AppWindow, PathBuf) + 'static,
    ) -> Self {
        Self { current: Box::new(current), apply: Box::new(apply) }
    }

    pub(super) fn commit(self, ui: &AppWindow, path: PathBuf) {
        if (self.current)(ui) {
            (self.apply)(ui, path);
        }
    }
}

thread_local! {
    // 同一界面只接受最后一次浏览请求，避免慢盘恢复后连续弹窗。
    static DIRECTORY_REQUEST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(super) async fn probe_directory(
    entered: String,
    probe: impl FnOnce(&str) -> Option<PathBuf> + Send + 'static,
    ready: impl FnOnce(Option<PathBuf>),
) -> Result<(), String> {
    if entered.is_empty() {
        ready(None);
        return Ok(());
    }
    let (sender, receiver) = futures_channel::oneshot::channel();
    std::thread::Builder::new()
        .name("directory-probe".into())
        .spawn(move || {
            let _ = sender.send(probe(&entered));
        })
        .map_err(|error| format!("无法启动目录检查：{error}"))?;
    ready(receiver.await.map_err(|_| "目录检查意外退出".to_owned())?);
    Ok(())
}

pub(super) fn pick_directory(
    ui: &AppWindow,
    title: &'static str,
    entered: &str,
    choice: DirectoryChoice,
) {
    let request = DIRECTORY_REQUEST.get().wrapping_add(1);
    DIRECTORY_REQUEST.set(request);
    let page = ui.get_active_page();
    let busy = ui.get_busy();
    let weak = ui.as_weak();
    let entered = entered.to_owned();
    let current = move |ui: &AppWindow| {
        DIRECTORY_REQUEST.get() == request
            && ui.get_active_page() == page
            && (busy || !ui.get_busy())
            && !super::exit_paused()
            && !super::exit_stopping()
    };
    if let Err(error) = slint::spawn_local(async move {
        let result = probe_directory(entered, directory_dialog_start, |start| {
            let Some(ui) = weak.upgrade() else { return };
            if !current(&ui) || !(choice.current)(&ui) {
                return;
            }
            pick_directory_with(title, start, open_directory, |path| {
                if current(&ui) {
                    choice.commit(&ui, path);
                }
            });
        }).await;
        if let Err(error) = result {
            tracing::error!(component = "gui", event = "directory_probe_failed", title, %error, "无法检查目录选择起点");
            if let Some(ui) = weak.upgrade().filter(current) {
                show_error(&ui, error);
            }
        }
    }) {
        tracing::error!(component = "gui", event = "directory_picker_schedule_failed", title, %error, "无法调度目录选择器");
        show_error(ui, format!("无法打开目录选择器：{error}"));
    }
}

fn open_directory(title: &str, start: Option<PathBuf>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(start) = start {
        dialog = dialog.set_directory(start);
    }
    dialog.pick_folder()
}

fn pick_directory_with(
    title: &str,
    start: Option<PathBuf>,
    pick: impl FnOnce(&str, Option<PathBuf>) -> Option<PathBuf>,
    apply: impl FnOnce(PathBuf),
) {
    let request_id = jchtools_foundation::logging::new_operation_id();
    tracing::info!(component = "gui", event = "directory_picker_started", operation_id = %request_id, request_id = %request_id, attempt = 1, title, ?start, "打开目录选择器");
    if let Some(path) = pick(title, start) {
        tracing::info!(component = "gui", event = "directory_picker_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, path = %path.display(), "已选择目录");
        apply(path);
    } else {
        tracing::info!(component = "gui", event = "directory_picker_cancelled", operation_id = %request_id, request_id = %request_id, attempt = 1, "目录选择已取消或对话框未返回路径");
    }
}

/// M-08：解析拆分大小输入——正数十进制（可含小数），按 KB（1024）/ MB（1024×1024）
/// 换算后必须为整数字节；非法输入报字段错误，不自动截断或钳制。
pub(super) fn parse_size_bytes(text: &str, unit_index: i32) -> Result<u64, String> {
    let multiplier: u64 = if unit_index == 1 { 1024 * 1024 } else { 1024 };
    let trimmed = text.trim();
    let (whole, frac) = trimmed
        .split_once('.')
        .map_or((trimmed, ""), |(w, f)| (w, f));
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() && frac.is_empty() {
        return Err("请输入大于 0 的数字（可用小数，换算后须为整数字节）".into());
    }
    if !digits(whole) || !digits(frac) {
        return Err("大小只接受非负十进制数字".into());
    }
    let whole_value: u64 = if whole.is_empty() {
        0
    } else {
        whole
            .parse()
            .map_err(|_| "数值超出允许的范围".to_string())?
    };
    let base = whole_value
        .checked_mul(multiplier)
        .ok_or_else(|| "数值超出允许的范围".to_string())?;
    if frac.is_empty() {
        if base == 0 {
            return Err("拆分大小必须大于 0".into());
        }
        return Ok(base);
    }
    // 去掉不影响数值的尾零；KB/MB 的整数字节小数最多分别需要 10/20 位。
    // 使用 u128 计算中间量，避免合法的 1 字节 MB 小数被 u64 的 10^20 拒绝。
    let frac = frac.trim_end_matches('0');
    if frac.len() > if unit_index == 1 { 20 } else { 10 } {
        return Err("换算后不是整数字节".into());
    }
    let frac_value: u128 = if frac.is_empty() {
        0
    } else {
        frac.parse().map_err(|_| "数值超出允许的范围".to_string())?
    };
    let digits_count = u32::try_from(frac.len()).unwrap_or(u32::MAX);
    let denom = 10u128
        .checked_pow(digits_count)
        .ok_or_else(|| "数值超出允许的范围".to_string())?;
    let scaled = frac_value * u128::from(multiplier);
    if !scaled.is_multiple_of(denom) {
        return Err("换算后不是整数字节（如 0.1 KB = 102.4 字节）".into());
    }
    let fractional_bytes =
        u64::try_from(scaled / denom).map_err(|_| "数值超出允许的范围".to_string())?;
    // 合法性判定看换算后的总量：整数部分为 0 的小数（如 0.5 MB）在汇总后才见真值，
    // 提前判 base==0 会把合法小数输入误拒（回归见 split_size_accepts_integral_fractions）。
    let total = base
        .checked_add(fractional_bytes)
        .ok_or_else(|| "数值超出允许的范围".to_string())?;
    if total == 0 {
        return Err("拆分大小必须大于 0".into());
    }
    Ok(total)
}

/// MD 整理合并输出文件名（M-07）：去掉首尾空白，不含路径分隔符，自动补 `.md` 后缀。
pub(super) fn normalize_output_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("请填写输出文件名".into());
    }
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return Err("输出文件名不能包含路径分隔符".into());
    }
    if jchtools_file_core::fsutil::validate_component(name).is_err() {
        return Err(format!("输出文件名「{name}」不是合法的 Windows 文件名"));
    }
    if name.to_ascii_lowercase().ends_with(".md") {
        Ok(name.to_owned())
    } else {
        Ok(format!("{name}.md"))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{model_fixture::model, run::initial_state, Database};
    use super::*;
    use jchtools_file_core::model::Summary;

    const DENY_FILE_IO: FileTaskIo = FileTaskIo {
        analyze: |_, _, _| panic!("不得启动真实分析引擎"),
        apply: |_, _| panic!("不得启动真实整理引擎"),
        extract: |_, _, _, _| panic!("不得启动真实解压引擎"),
    };

    #[test]
    fn organizer_refuses_to_apply_until_plan_changes_are_visible() {
        let mut state = initial_state();
        let blocked =
            |state: &State, apply, ready| match organizer_preflight(state, apply, ready, "data") {
                Err(error) => error.to_string(),
                Ok(_) => panic!("不应允许启动"),
            };
        state.pending_selection = 1;
        assert!(blocked(&state, false, false).contains("仍在进行"));
        state.pending_selection = 0;
        state.plan_recompute_inflight = 1;
        assert!(blocked(&state, true, true).contains("仍在进行"));
        state.plan_recompute_inflight = 0;
        state.plan_recompute_failed = true;
        assert!(blocked(&state, true, true).contains("重算失败"));
        assert!(matches!(
            organizer_preflight(&state, false, false, "data"),
            Ok(OrganizerJob::Analyze(_, _))
        ));
        state.plan_recompute_failed = false;
        state.plan_page_pending = true;
        assert!(blocked(&state, true, true).contains("等待更新"));
        state.plan_page_pending = false;
        assert!(blocked(&state, true, false).contains("等待更新"));
        assert!(blocked(&state, true, true).contains("还没有"));
        state.task = Some("plan".into());
        state
            .invalid_rule_inputs
            .insert("hash_workers".into(), "x".into());
        assert!(blocked(&state, true, true).contains("非负整数"));
        state.invalid_rule_inputs.clear();
        state.config.hash_workers = 0;
        assert!(blocked(&state, true, true).contains("Hash"));
        state.config.hash_workers = 1;
        assert!(matches!(
            organizer_preflight(&state, true, true, "data"),
            Ok(OrganizerJob::Apply(path)) if path == Path::new("plan")
        ));
    }

    #[test]
    fn extract_preflight_rejects_bad_drafts_and_out_of_range_configuration() {
        let mut state = initial_state();
        state
            .invalid_rule_inputs
            .insert("max_depth".into(), "no".into());
        let error = extract_preflight(&state).err().unwrap();
        assert!(error.to_string().contains("非负整数"));
        state.invalid_rule_inputs.clear();
        state.config.max_depth = 65;
        assert!(extract_preflight(&state)
            .err()
            .unwrap()
            .to_string()
            .contains("1～64"));
        state.config.max_depth = 64;
        assert_eq!(extract_preflight(&state).unwrap().max_depth, 64);
    }

    #[test]
    fn cancelled_reanalysis_cannot_reauthorize_a_failed_recompute() {
        let state = Rc::new(RefCell::new(initial_state()));
        let ui = model();
        ui.set_directory("data".into());
        state.borrow_mut().task = Some("old".into());
        state.borrow_mut().plan_recompute_failed = true;
        let (_, control) = prepare_organizer_start(&ui, &state, false, false).unwrap();
        control.cancel();
        // 取消后即便旧页和就绪快照再次到达，也不能放行旧库。
        state.borrow_mut().plan_page_pending = false;
        assert!(organizer_preflight(&state.borrow(), true, true, "data").is_err());
    }

    #[test]
    fn extract_start_revokes_overlapping_plan_even_before_cancel() {
        for (directory, overlaps) in [("data", true), ("data/A/in", true), ("data/AB", false)] {
            let state = Rc::new(RefCell::new(initial_state()));
            state.borrow_mut().task = Some("old".into());
            let ui = model();
            ui.set_directory(directory.into());
            ui.set_organizer_directory_draft("data/A".into());
            ui.set_plan_editable(true);
            let job = prepare_extract_start(&ui, &state, false).unwrap();
            job.control.cancel();
            assert_eq!(ui.get_plan_editable(), !overlaps);
            assert_eq!(organizer_preflight(&state.borrow(), true, true, "data/A").is_err(), overlaps);
        }
    }

    #[test]
    fn starting_new_work_discards_previous_cancellation_and_page_state() {
        let mut state = initial_state();
        let previous = reset_task_run(&mut state, RuntimeMode::Organizer);
        previous.cancel();
        state.logs.push_back("旧任务日志".into());
        state.close_after = true;
        state.page = 2;
        state.page_starts = vec![0, 101, 201];
        state.plan_recompute_failed = true;
        state.readiness_status_pending.set(true);
        let current = reset_task_run(&mut state, RuntimeMode::Organizer);
        reset_organizer_progress(&mut state, true);
        assert!(!current.is_cancelled() && state.close_after && state.logs.is_empty());
        assert!(state.plan_page_pending && !state.readiness_status_pending.get());
        assert!(state.plan_recompute_failed);
        assert_eq!((state.page, state.page_starts.as_slice()), (0, &[0][..]));

        state.planned = 253;
        reset_task_run(&mut state, RuntimeMode::Extract);
        reset_extract_progress(&mut state);
        assert!(!state.applying && state.extracting && state.planned == 0);
    }

    #[test]
    fn organizer_start_shows_read_only_analysis_but_preserves_notice_for_execution() {
        let state = Rc::new(RefCell::new(initial_state()));
        let ui = model();
        ui.set_directory("input".into());
        ui.set_notice_text("上一任务的说明".into());
        ui.set_status("旧状态".into());
        ui.set_paused(true);
        ui.set_log_text("旧日志".into());
        ui.set_error_text("旧错误".into());
        assert!(prepare_organizer_start(&ui, &state, true, false).is_none());
        assert_eq!(ui.get_status().as_str(), "旧状态");
        assert_eq!(ui.get_notice_text().as_str(), "上一任务的说明");

        let (job, control) = prepare_organizer_start(&ui, &state, false, false).unwrap();
        assert!(matches!(job, OrganizerJob::Analyze(path, _) if path == Path::new("input")));
        assert!(ui.get_busy() && !ui.get_ready() && !ui.get_paused());
        assert!(ui.get_status().as_str().contains("只读，不会改动任何文件"));
        assert_eq!(ui.get_panel(), 2);
        assert!(ui.get_log_text().is_empty() && ui.get_error_text().is_empty());
        assert!(ui.get_notice_text().is_empty());
        assert!(prepare_organizer_start(&ui, &state, false, false).is_none());
        state.borrow().cancel_all_running();
        assert!(control.is_cancelled());

        ui.set_busy(false);
        ui.set_ready(true);
        ui.set_notice_text("Git 项目整体归类".into());
        state.borrow_mut().task = Some("ready-plan".into());
        assert!(prepare_organizer_start(&ui, &state, false, true).is_none());
        assert!(ui.get_error_text().as_str().contains("等待更新后的计划"));
        assert!(!ui.get_busy());

        state.borrow_mut().plan_page_pending = false;
        let (job, _) = prepare_organizer_start(&ui, &state, false, true).unwrap();
        assert!(matches!(job, OrganizerJob::Apply(task) if task == Path::new("ready-plan")));
        assert_eq!(ui.get_notice_text().as_str(), "Git 项目整体归类");
        assert!(ui.get_error_text().is_empty());
        assert_eq!(ui.get_status().as_str(), "正在执行已确认的整理计划");
        assert!(!ui.get_ready() && state.borrow().applying);
    }

    #[test]
    fn extract_rejects_invalid_preflight_without_resetting_previous_failure_history() {
        let state = Rc::new(RefCell::new(initial_state()));
        let ui = model();
        ui.set_directory("archives".into());
        ui.set_fail_ready(true);
        ui.set_fail_total(7);
        ui.set_quarantined_count(5);
        ui.set_fail_page_label("第 2 页".into());
        ui.set_fail_prev_enabled(true);
        ui.set_notice_text("上一任务的隔离说明".into());
        {
            let mut state = state.borrow_mut();
            state.config.max_entries = 0;
            state.extract_task = Some("old".into());
            state.fail_page = 1;
            state.fail_page_starts = vec![0, 101];
            state.fail_gen = 17;
        }
        assert!(prepare_extract_start(&ui, &state, true).is_none());
        assert!(ui.get_error_text().is_empty());
        assert!(prepare_extract_start(&ui, &state, false).is_none());
        assert!(ui.get_error_text().as_str().contains("压缩包条目上限"));
        assert!(ui.get_fail_ready() && !ui.get_busy());
        assert_eq!(ui.get_fail_total(), 7);
        assert_eq!(state.borrow().fail_gen, 17);

        state.borrow_mut().config.max_entries = 100;
        let job = prepare_extract_start(&ui, &state, false).unwrap();
        assert_eq!(job.directory, Path::new("archives"));
        assert!(ui.get_busy() && !ui.get_fail_ready());
        assert_eq!(ui.get_panel(), 1);
        assert_eq!(ui.get_fail_page_label().as_str(), "第 1 页");
        assert_eq!((ui.get_fail_total(), ui.get_quarantined_count()), (0, 0));
        assert!(!ui.get_fail_prev_enabled() && !ui.get_fail_next_enabled());
        assert!(ui.get_status().as_str().contains("永久删除"));
        assert!(ui.get_status().as_str().contains("取消的包保留"));
        assert!(ui.get_error_text().is_empty() && ui.get_notice_text().is_empty());
        let state = state.borrow();
        assert!(state.extracting && state.extract_task.is_none());
        assert_eq!(
            (
                state.fail_gen,
                state.fail_page,
                state.fail_page_starts.as_slice()
            ),
            (18, 0, &[0][..])
        );
    }

    #[test]
    fn apply_updates_progress_only_for_work_that_has_not_been_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path()).unwrap();
        drop(db);
        for (path, expected_count, cancelled) in [
            (dir.path().to_path_buf(), 0, false),
            (dir.path().join("missing"), 20, false),
            (dir.path().to_path_buf(), 20, true),
        ] {
            let ui = model();
            let state = Rc::new(RefCell::new(initial_state()));
            state.borrow_mut().task = Some(path.clone());
            ui.set_ready(true);
            let mut launch = None;
            start_task(&ui, &state, false, true, |job| launch = Some(job));
            let control = state.borrow().control.clone().unwrap();
            control.set_planned(20);
            if cancelled {
                state.borrow().cancel_all_running();
            }
            let (live, live_in) = control::event_channel();
            let (done, terminal) = mpsc::channel();
            launch
                .unwrap()
                .spawn_with(
                    TaskEvents {
                        live,
                        finish: move |event| done.send(event).is_ok(),
                    },
                    FileTaskIo {
                        apply: |task, context| {
                            context.status(format!(
                                "正在执行 {} 项",
                                context.control.planned().unwrap()
                            ));
                            Ok(TaskResult {
                                directory: task.into(),
                                summary: Summary::default(),
                            })
                        },
                        ..DENY_FILE_IO
                    },
                )
                .join()
                .unwrap();
            if cancelled {
                assert!(
                    matches!(terminal.try_recv(), Ok(Event::Cancelled(error)) if error.contains("任务已取消"))
                );
            } else {
                assert!(
                    matches!(live_in.try_recv(), Ok(Event::Status(text)) if text == format!("正在执行 {expected_count} 项"))
                );
                assert!(matches!(terminal.try_recv(), Ok(Event::Done(task, _)) if task == path));
            }
            assert_eq!(control.planned(), Some(expected_count));
            assert!(live_in.try_recv().is_err() && terminal.try_recv().is_err());
        }
    }

    #[test]
    fn cancelled_analysis_never_scans_and_success_returns_ready_instead_of_done() {
        for cancelled in [true, false] {
            let state = Rc::new(RefCell::new(initial_state()));
            let ui = model();
            ui.set_directory("data".into());
            let mut launch = None;
            start_task(&ui, &state, false, false, |job| launch = Some(job));
            if cancelled {
                state.borrow().cancel_all_running();
            }
            let (live, live_in) = control::event_channel();
            let (done, terminal) = mpsc::channel();
            launch
                .unwrap()
                .spawn_with(
                    TaskEvents {
                        live,
                        finish: move |event| done.send(event).is_ok(),
                    },
                    FileTaskIo {
                        analyze: |input, _, context| {
                            assert_eq!(input, Path::new("data"));
                            context.status("只读分析中");
                            Ok(TaskResult {
                                directory: "plan".into(),
                                summary: Summary::default(),
                            })
                        },
                        ..DENY_FILE_IO
                    },
                )
                .join()
                .unwrap();
            if cancelled {
                assert!(
                    matches!(terminal.try_recv(), Ok(Event::Cancelled(error)) if error.contains("任务已取消"))
                );
                assert!(live_in.try_recv().is_err());
            } else {
                assert!(
                    matches!(live_in.try_recv(), Ok(Event::Status(text)) if text == "只读分析中")
                );
                assert!(
                    matches!(terminal.try_recv(), Ok(Event::Ready(path, _)) if path == Path::new("plan"))
                );
            }
        }
    }

    #[test]
    fn extract_failure_page_is_available_before_delayed_task_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let ui = model();
        let state = Rc::new(RefCell::new(initial_state()));
        ui.set_directory(dir.path().to_str().unwrap().into());
        state.borrow_mut().extract_generation = 5;
        let job = prepare_extract_start(&ui, &state, false).unwrap();
        let (fail_sender, fail_receiver) = mpsc::channel();
        let job = ExtractJob { fail_sender, ..job };
        let (live, _) = control::event_channel();
        let (done, terminal) = mpsc::channel();
        let (start, wait_for_start) = mpsc::channel();
        let (finish, wait_for_finish) = mpsc::channel();
        let (logged, wait_for_log) = mpsc::channel();
        let bound = std::time::Duration::from_secs(2);
        let worker = spawn_extract_job(
            TaskEvents {
                live,
                finish: move |event| done.send(event).is_ok(),
            },
            job,
            move |input, _, _, task_created| {
                wait_for_start.recv_timeout(bound)?;
                let task = input.join("task");
                let db = Database::create(&task)?;
                task_created(&task);
                db.log("解压", "bad.zip", "", "失败", "无法读取压缩包", 0)?;
                logged.send(())?;
                wait_for_finish.recv_timeout(bound)?;
                anyhow::bail!("解压任务已停止")
            },
        );
        assert!(fail_receiver.try_recv().is_err());
        start.send(()).unwrap();
        let FailChannelMsg::TaskFound(path, 5) = fail_receiver.recv_timeout(bound).unwrap() else {
            panic!("任务库就绪后必须立即通知本次解压的失败列表")
        };
        assert_eq!(path, dir.path().join("task"));
        wait_for_log.recv_timeout(bound).unwrap();
        let page = super::super::fail_list::query_fail_page(&path, 0, 0, 5).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].source, "bad.zip");
        assert!(terminal.try_recv().is_err(), "运行中就应可查看失败明细");
        finish.send(()).unwrap();
        worker.join().unwrap();
        assert!(matches!(
            terminal.try_recv(),
            Ok(Event::ExtractStopped { path: Some(stopped), reason, cancelled: false, .. })
                if stopped == path && reason == "解压任务已停止"
        ));
    }

    #[test]
    fn cancelled_extract_does_not_open_state_or_start_engine() {
        let ui = model();
        let state = Rc::new(RefCell::new(initial_state()));
        ui.set_directory("archives".into());
        let mut launch = None;
        start_extract(&ui, &state, false, |job| launch = Some(job));
        assert!(ui.get_busy());
        state.borrow().cancel_all_running();
        let (live, _) = control::event_channel();
        let (terminal, result) = mpsc::channel();
        launch
            .unwrap()
            .spawn_with(
                TaskEvents {
                    live,
                    finish: move |event| terminal.send(event).is_ok(),
                },
                DENY_FILE_IO,
            )
            .join()
            .unwrap();
        assert!(
            matches!(result.try_recv(), Ok(Event::ExtractStopped { path: None, summary: None, reason, cancelled: true }) if reason.contains("任务已取消"))
        );
        assert!(result.try_recv().is_err());
    }

    #[test]
    fn worker_delivers_one_terminal_event_even_on_engine_error_or_panic() {
        let mut received = Vec::new();
        run_event_worker(
            "后台意外退出",
            || Ok(Event::Done("plan".into(), Summary::default())),
            |event| {
                received.push(event);
                true
            },
        );
        run_event_worker(
            "后台意外退出",
            || Err(anyhow::anyhow!("原始原因").context("引擎失败")),
            |event| {
                received.push(event);
                true
            },
        );
        run_event_worker(
            "后台意外退出",
            || panic!("内部细节"),
            |event| {
                received.push(event);
                false
            },
        );
        let [Event::Done(_, _), Event::Failed(error), Event::Failed(panic)] = received.as_slice()
        else {
            panic!("每次运行只应发布一个终态");
        };
        assert_eq!(error, "引擎失败: 原始原因");
        assert_eq!(panic, "后台意外退出");
    }

    #[test]
    fn picker_leaves_input_unchanged_on_cancel_and_commits_only_the_selected_directory() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut selection = first.path().to_path_buf();
        let entered = selection.to_str().unwrap().to_owned();
        pick_directory_with(
            "选择目录",
            directory_dialog_start(&entered),
            |_, start| {
                assert_eq!(start.as_deref(), Some(first.path()));
                None
            },
            |path| selection = path,
        );
        assert_eq!(selection, first.path());
        pick_directory_with(
            "选择目录",
            directory_dialog_start(&entered),
            |_, _| Some(second.path().to_path_buf()),
            |path| selection = path,
        );
        assert_eq!(selection, second.path());
    }

    #[test]
    fn parsed_split_size_distinguishes_zero_and_fractional_byte_from_overflow() {
        assert_eq!(parse_size_bytes(".0009765625", 0), Ok(1));
        assert!(parse_size_bytes("0.000", 0).unwrap_err().contains("大于 0"));
        assert!(parse_size_bytes("0.00000000001", 0)
            .unwrap_err()
            .contains("整数字节"));
        assert!(parse_size_bytes("18014398509481984", 0)
            .unwrap_err()
            .contains("超出"));
        assert_eq!(normalize_output_name(" archive "), Ok("archive.md".into()));
        assert!(normalize_output_name("COM1")
            .unwrap_err()
            .contains("Windows"));
    }
}
