//! 转 Markdown 页：组件就绪检查、预检与转换启动接线（自 gui.rs 拆分）。
use super::settings::AssetChecks;
use super::{
    markdown, pick_directory, AppWindow, Arc, ComponentHandle, ConvertCounts, Duration, Event,
    EventSender, FormatGroup, Instant, Ordering, PageKey, PathBuf, Rc, RefCell, Result, RuntimeMode,
    State,
};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::thread::{self, JoinHandle};

pub(super) fn wire_markdown_converter(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
) {
    let out = out.clone();
    wire_converter_with(
        ui,
        state,
        pick_tool_directory,
        super::exit_paused,
        move |job| {
            let out = out.clone();
            let _ = spawn_preflight(
                job,
                markdown::readiness_for_groups_cancelable,
                move |event| {
                    let _ = out.send(event);
                },
            );
        },
    );
}

type PreflightJob = (u64, markdown::Options, Arc<AtomicBool>);

fn wire_converter_with(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    pick: impl Fn(&AppWindow, &str, &str) -> Option<PathBuf> + Clone + 'static,
    exit_paused: impl Fn() -> bool + 'static,
    submit: impl Fn(PreflightJob) + 'static,
) {
    {
        let weak = ui.as_weak();
        ui.on_convert_timeout_edited(move || {
            if let Some(ui) = weak.upgrade() {
                report_timeout(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let pick = pick.clone();
        ui.on_convert_choose_input(move || {
            if let Some(ui) = weak.upgrade() {
                choose_conversion_directory(&ui, ConversionDirectory::Input, |title, entered| {
                    pick(&ui, title, entered)
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_convert_choose_output(move || {
            if let Some(ui) = weak.upgrade() {
                choose_conversion_directory(&ui, ConversionDirectory::Output, |title, entered| {
                    pick(&ui, title, entered)
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_convert_start(move || {
            if let Some(ui) = weak.upgrade() {
                if let Some(job) = prepare_conversion(&ui, &state, exit_paused()) {
                    submit(job);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_convert_stop(move || {
            stop_conversion(weak.upgrade().as_ref(), &state);
        });
    }
}

enum ConversionDirectory {
    Input,
    Output,
}

// 复用目录选择器的起点、取消语义与日志，页面只负责把选中结果写回自己的字段。
pub(super) fn pick_tool_directory(ui: &AppWindow, title: &str, entered: &str) -> Option<PathBuf> {
    let mut chosen = None;
    pick_directory(ui, title, entered, |_, path| chosen = Some(path));
    chosen
}

fn choose_conversion_directory(
    ui: &AppWindow,
    field: ConversionDirectory,
    pick: impl FnOnce(&str, &str) -> Option<PathBuf>,
) {
    let (title, current) = match field {
        ConversionDirectory::Input => ("选择待转换目录", ui.get_convert_input_dir()),
        ConversionDirectory::Output => ("选择 Markdown 输出目录", ui.get_convert_output_dir()),
    };
    if let Some(path) = pick(title, current.as_str()) {
        let value = path.display().to_string().into();
        match field {
            ConversionDirectory::Input => ui.set_convert_input_dir(value),
            ConversionDirectory::Output => ui.set_convert_output_dir(value),
        }
    }
}

fn stop_conversion(ui: Option<&AppWindow>, state: &RefCell<State>) {
    let preparing = {
        let state = state.borrow();
        if !state.convert_preparing && state.runtime != RuntimeMode::MarkdownConverter {
            return;
        }
        let Some(cancel) = &state.convert_cancel else {
            return;
        };
        cancel.store(true, Ordering::Release);
        state.convert_preparing
    };
    if let Some(ui) = ui {
        show_stop(ui, preparing);
    }
}

fn report_timeout(ui: &AppWindow) {
    ui.set_convert_timeout_error(
        parse_validate_timeout_secs(ui.get_convert_timeout_secs().as_str())
            .err()
            .unwrap_or_default()
            .into(),
    );
}

fn show_stop(ui: &AppWindow, preparing: bool) {
    let (tool_status, status) = if preparing {
        ("正在取消启动前检查…", "正在取消转 Markdown 启动前检查")
    } else {
        (
            "正在停止；等待当前操作安全结束",
            "正在停止转 Markdown；不会开始下一文件",
        )
    };
    ui.set_convert_status(tool_status.into());
    if ui.get_active_page() == PageKey::MarkdownConverter {
        ui.set_status(status.into());
    }
}

fn selected_conversion_groups(ui: &AppWindow) -> impl Iterator<Item = FormatGroup> {
    [
        (ui.get_convert_pdf(), FormatGroup::Pdf),
        (ui.get_convert_office(), FormatGroup::Office),
        (ui.get_convert_images(), FormatGroup::Images),
        (ui.get_convert_media(), FormatGroup::Media),
        (ui.get_convert_other(), FormatGroup::Other),
    ]
    .into_iter()
    .filter_map(|(selected, group)| selected.then_some(group))
}

fn readiness_group(
    mut groups: impl Iterator<Item = FormatGroup>,
    runtime_dir: &str,
    confirmed: bool,
) -> Result<FormatGroup, &'static str> {
    if runtime_dir.trim().is_empty() {
        return Err("请前往设置检查随包基础资产；音频转写资产需主动下载");
    }
    if !confirmed {
        return Err("请前往设置检查已安装组件");
    }
    // 文档（含混合筛选）和纯媒体使用不同门槛。
    let first = groups.next().ok_or("至少选择一种转换类型")?;
    Ok(if first == FormatGroup::Media {
        groups
            .find(|group| *group != FormatGroup::Media)
            .unwrap_or(first)
    } else {
        first
    })
}

/// 异步检查已安装的可选组件；只读校验可能很慢，绝不阻塞 Slint 事件线程。
pub(super) fn start_markdown_readiness(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
) {
    let out = out.clone();
    let _ = dispatch_readiness(
        ui,
        state,
        markdown::readiness_for_groups_at,
        markdown::readiness_for_groups,
        move |event| {
            let _ = out.send(event);
        },
    );
}

fn dispatch_readiness(
    ui: &AppWindow,
    state: &RefCell<State>,
    check_at: impl FnOnce(&[FormatGroup], &Path) -> Result<(), String> + Send + 'static,
    check_default: impl FnOnce(&[FormatGroup]) -> Result<(), String> + Send + 'static,
    publish: impl FnOnce(Event) + Send + 'static,
) -> Option<JoinHandle<()>> {
    let job = prepare_readiness(ui, state)?;
    #[cfg(feature = "perf-tracing")]
    let parent = tracing::Span::current();
    jchtools_foundation::perf_span!("gui_markdown_readiness_dispatch");
    Some(thread::spawn(move || {
        #[cfg(feature = "perf-tracing")]
        let _parent = parent.enter();
        let status = job.check(|group, root| match root {
            Some(root) => check_at(&[group], root),
            None => check_default(&[group]),
        });
        publish(Event::Status(status));
    }))
}

struct ReadinessJob {
    generation: u64,
    group: FormatGroup,
    root: Option<Arc<Path>>,
}

impl ReadinessJob {
    fn check(self, check: impl FnOnce(FormatGroup, Option<&Path>) -> Result<(), String>) -> String {
        jchtools_foundation::perf_span!("gui_markdown_readiness");
        let generation = self.generation;
        // T-05/T-06：按当前勾选的场景检查必需组件，缺失时开始按钮保持关闭。
        let (_ok, status) =
            readiness_status(generation, || check(self.group, self.root.as_deref()));
        #[cfg(feature = "perf-tracing")]
        tracing::info!(
            target: "perf",
            event = "gui_markdown_readiness_checked",
            generation,
            ok = _ok,
        );
        status
    }
}

fn prepare_readiness(ui: &AppWindow, state: &RefCell<State>) -> Option<ReadinessJob> {
    // 刻意收窄：只看转 Markdown 自身的忙态，不含 snap_initializing（截图初始化
    // 不阻塞就绪检查）；与 gui_activity_in_flight 的五 getter 合取不同是故意的。
    if ui.get_busy() {
        let mut s = state.borrow_mut();
        // 切页时其他文件任务占用执行槽，交给事件泵在空闲后按最新选择补查。
        if s.runtime != RuntimeMode::MarkdownConverter {
            s.convert_readiness_missed = true;
        }
        return None;
    }
    if state.borrow().asset_checks.restoring()
        || ui.get_convert_initializing()
        || ui.get_convert_runtime_saving()
        || ui.get_convert_preparing()
    {
        return None;
    }
    let runtime_dir = ui.get_convert_runtime_dir();
    if runtime_dir.trim().is_empty() {
        ui.set_convert_runtime_confirmed(false);
    }
    let selection = readiness_group(
        selected_conversion_groups(ui),
        runtime_dir.as_str(),
        ui.get_convert_runtime_confirmed(),
    );
    ui.set_convert_ready(false);
    let group = match selection {
        Ok(group) => group,
        Err(message) => {
            let mut s = state.borrow_mut();
            s.convert_readiness_missed = false;
            s.asset_checks.convert_active = None;
            s.convert_readiness_generation = s.convert_readiness_generation.wrapping_add(1);
            ui.set_convert_status(message.into());
            return None;
        }
    };

    ui.set_convert_status("正在检查已安装组件…".into());
    let dispatch = {
        let s = &mut *state.borrow_mut();
        s.convert_readiness_missed = false;
        next_readiness(
            &mut s.asset_checks,
            &mut s.convert_readiness_generation,
            group,
        )
    };
    dispatch.map(|(generation, root)| ReadinessJob {
        generation,
        group,
        root,
    })
}

fn next_readiness(
    checks: &mut AssetChecks,
    generation: &mut u64,
    group: FormatGroup,
) -> Option<(u64, Option<Arc<Path>>)> {
    let pending = &mut checks.convert_pending[usize::from(group == FormatGroup::Media)];
    if let Some(generation) = *pending {
        checks.convert_active = Some(generation);
        return None;
    }
    *generation = generation.wrapping_add(1);
    *pending = Some(*generation);
    checks.convert_active = *pending;
    Some((*generation, checks.root.clone()))
}

fn readiness_status(generation: u64, check: impl FnOnce() -> Result<(), String>) -> (bool, String) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check))
        .unwrap_or_else(|_| Err("转 Markdown 组件检查意外退出，请重试".to_string()));
    let ok = result.is_ok();
    let message = result
        .as_ref()
        .err()
        .map_or("已安装组件就绪，可离线使用", String::as_str);
    (
        ok,
        format!(
            "CONVERTER_READINESS|{generation}|{}|{message}",
            i32::from(ok)
        ),
    )
}

// 转换页不提供组件初始化：就绪状态由按场景的 start_markdown_readiness 呈现，
// 修复入口在设置页。

pub(super) fn parse_validate_timeout_secs(value: &str) -> Result<u64, String> {
    let timeout_secs = value
        .parse::<u64>()
        .map_err(|_| "单文件超时必须是正整数秒数".to_string())?;
    if timeout_secs == 0 {
        return Err("单文件超时必须大于 0".into());
    }
    if Instant::now()
        .checked_add(Duration::from_secs(timeout_secs))
        .is_none()
    {
        return Err("单文件超时超出系统可表示范围".into());
    }
    Ok(timeout_secs)
}

fn spawn_preflight(
    (generation, options, cancel): PreflightJob,
    check: impl FnOnce(&[FormatGroup], &AtomicBool) -> Result<(), String> + Send + 'static,
    publish: impl FnOnce(Event) + Send + 'static,
) -> JoinHandle<()> {
    thread::spawn(move || {
        publish(Event::Status(preflight(
            generation,
            &options,
            &cancel,
            |groups| check(groups, &cancel),
        )));
    })
}

fn prepare_conversion(
    ui: &AppWindow,
    state: &RefCell<State>,
    exit_paused: bool,
) -> Option<PreflightJob> {
    // 刻意收窄：只看转 Markdown 自身的忙态与就绪标志，不含 snap_initializing；
    // 与 gui_activity_in_flight 的五 getter 合取不同是故意的。
    if exit_paused
        || ui.get_busy()
        || ui.get_convert_preparing()
        || ui.get_convert_initializing()
        || ui.get_convert_runtime_saving()
        || !ui.get_convert_ready()
    {
        return None;
    }
    let timeout_secs = match parse_validate_timeout_secs(ui.get_convert_timeout_secs().as_str()) {
        Ok(timeout_secs) => {
            ui.set_convert_timeout_error("".into());
            timeout_secs
        }
        Err(error) => {
            ui.set_convert_timeout_error(error.clone().into());
            ui.set_error_text(error.into());
            return None;
        }
    };
    let groups: Vec<_> = selected_conversion_groups(ui).collect();
    if groups.is_empty() {
        ui.set_error_text("至少选择一种转换类型".into());
        return None;
    }
    let options = markdown::Options {
        input_dir: ui.get_convert_input_dir().as_str().into(),
        output_dir: ui.get_convert_output_dir().as_str().into(),
        flat: ui.get_convert_flat(),
        groups,
        timeout_secs,
    };
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let generation = {
        let mut s = state.borrow_mut();
        s.convert_cancel = Some(cancel.clone());
        s.convert_preparing = true;
        s.convert_pending_options = Some(options.clone());
        // S1-05：新任务不继承上一任务错过的就绪补查标记。
        s.convert_readiness_missed = false;
        s.convert_preflight_generation = s.convert_preflight_generation.wrapping_add(1);
        s.convert_preflight_generation
    };
    ui.set_ready(false);
    ui.set_error_text("".into());
    ui.set_notice_text("".into());
    ui.set_convert_preparing(true);
    ui.set_convert_start_error("".into());
    ui.set_convert_status("正在检查所选组件和输入输出目录…".into());
    Some((generation, options, cancel))
}

fn preflight(
    generation: u64,
    options: &markdown::Options,
    cancel: &AtomicBool,
    readiness: impl FnOnce(&[FormatGroup]) -> Result<(), String>,
) -> String {
    let span = jchtools_foundation::logging::operation_span("markdown", "conversion_preflight");
    let _entered = span.enter();
    let check = || {
        if cancel.load(Ordering::Acquire) {
            return Err("用户取消检查".to_string());
        }
        markdown::check_directories(options)?;
        let result = readiness(&options.groups);
        if cancel.load(Ordering::Acquire)
            && (result.is_ok()
                || result
                    .as_ref()
                    .is_err_and(|error| markdown::confirmed_cancellation(error)))
        {
            return Err("用户取消检查".to_string());
        }
        result
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check))
        .unwrap_or_else(|_| Err("转 Markdown 开始前检查意外退出，请重试".to_string()));
    let ok = result.is_ok();
    let message = result.err().unwrap_or_default();
    if ok || message == "用户取消检查" {
        tracing::info!(
            event = "markdown_preflight_completed",
            generation,
            passed = ok,
            cancelled = !ok,
            "转 Markdown 开始前检查结束"
        );
    } else {
        // 此边界在解析、转换正文前，只产生本地目录和组件可用性诊断。
        tracing::error!(event = "markdown_preflight_failed", generation, input_dir = %options.input_dir.display(), output_dir = %options.output_dir.display(), reason = %jchtools_foundation::logging::safe_error(&message), task_started = false, "转 Markdown 开始前检查失败");
    }
    format!(
        "CONVERTER_PREFLIGHT|{generation}|{}|{message}",
        i32::from(ok)
    )
}

pub(super) fn launch_markdown_conversion(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    out: &EventSender,
    options: markdown::Options,
) {
    let out = out.clone();
    let _ = dispatch_conversion(
        ui,
        state,
        options,
        move |event| out.send(event).is_ok(),
        |options, cancel, emit| markdown::run(options, cancel, emit),
    );
}

fn dispatch_conversion(
    ui: &AppWindow,
    state: &RefCell<State>,
    options: markdown::Options,
    publish: impl Fn(Event) -> bool + Send + 'static,
    run: impl FnOnce(
            &markdown::Options,
            &AtomicBool,
            &dyn Fn(markdown::Event),
        ) -> Result<markdown::Summary, String>
        + Send
        + 'static,
) -> JoinHandle<()> {
    let cancel = enter_conversion(ui, state);
    let parent = tracing::Span::current();
    thread::spawn(move || {
        let _parent = parent.enter();
        run_conversion(publish, |emit| run(&options, &cancel, emit));
    })
}

fn enter_conversion(ui: &AppWindow, state: &RefCell<State>) -> Arc<AtomicBool> {
    let cancel = state
        .borrow()
        .convert_cancel
        .clone()
        .unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
    {
        let mut s = state.borrow_mut();
        s.convert_preparing = false;
        s.convert_pending_options = None;
        s.runtime = RuntimeMode::MarkdownConverter;
        s.started = Instant::now();
        s.convert_current.clear();
        s.convert_counts = ConvertCounts::default();
    }
    ui.set_convert_preparing(false);
    ui.set_convert_detail_text("".into());
    ui.set_convert_detail_open(false);
    ui.set_runtime_tool(PageKey::MarkdownConverter);
    ui.set_busy(true);
    ui.set_paused(false);
    ui.set_ready(false);
    ui.set_error_text("".into());
    ui.set_notice_text("".into());
    ui.set_convert_metrics("正在扫描…".into());
    ui.set_convert_progress(-1.0);
    ui.set_convert_progress_note("正在扫描".into());
    ui.set_convert_status("正在转换…".into());
    cancel
}

fn run_conversion(
    publish: impl Fn(Event) -> bool,
    run: impl FnOnce(&dyn Fn(markdown::Event)) -> Result<markdown::Summary, String>,
) {
    let text = conversion_worker(|| {
        run(&|event| {
            publish(Event::Status(conversion_event(event)));
        })
    });
    if !publish(Event::MdDone(text)) {
        tracing::warn!(
            component = "gui_worker",
            event = "gui_worker_delivery_failed",
            operation = "markdown_conversion",
            stage = "event_send",
            error_type = "gui_closed",
            "转 Markdown 后台结果无法投递到已关闭界面"
        );
    }
}

fn conversion_event(event: markdown::Event) -> String {
    match event {
        markdown::Event::Scan(markdown::ScanProgress::Enumerating { discovered }) => {
            format!("CONVERTER_SCAN|0|{discovered}")
        }
        markdown::Event::Scan(markdown::ScanProgress::Planning { discovered }) => {
            format!("CONVERTER_SCAN|1|{discovered}")
        }
        markdown::Event::Started { total } => format!("CONVERTER_STARTED|{total}"),
        markdown::Event::FileStarted {
            relative,
            index,
            total,
            timeout_secs,
        } => {
            format!(
                "CONVERTER_FILE_STARTED|{index}|{total}|{timeout_secs}|{}",
                relative.display()
            )
        }
        markdown::Event::FileFinished {
            relative,
            partial,
            success,
            fast,
            message,
        } => format!(
            "CONVERTER_FILE_FINISHED|{}|{}|{}|{}|{}",
            i32::from(partial),
            i32::from(success),
            i32::from(fast),
            relative.display(),
            message.replace('|', "／")
        ),
        markdown::Event::FileUnconfirmed { relative, message } => {
            format!("CONVERTER_FILE_UNCONFIRMED|{}|{message}", relative.display())
        }
        markdown::Event::Log(text) => format!("CONVERTER_LOG|{text}"),
        markdown::Event::FileCancelled { relative } => {
            format!("CONVERTER_FILE_CANCELLED|{}", relative.display())
        }
    }
}

fn conversion_worker(run: impl FnOnce() -> Result<markdown::Summary, String>) -> String {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .unwrap_or_else(|_| Err("转 Markdown 后台任务意外退出；已完成的输出保留".to_string()));
    match result {
        Ok(summary) => format!(
            "CONVERTER_DONE|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            summary.success,
            summary.partial,
            summary.failed,
            summary.skipped_existing,
            summary.skipped_duplicate,
            i32::from(summary.stopped),
            summary.fast,
            i32::from(summary.request_unconfirmed),
            summary.not_started
        ),
        Err(error) => format!("CONVERTER_FAIL|{error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::model_fixture::model;
    use super::*;
    use std::cell::Cell;
    use std::sync::mpsc;

    fn select_formats(ui: &AppWindow, groups: &[FormatGroup]) {
        ui.set_convert_pdf(groups.contains(&FormatGroup::Pdf));
        ui.set_convert_office(groups.contains(&FormatGroup::Office));
        ui.set_convert_images(groups.contains(&FormatGroup::Images));
        ui.set_convert_media(groups.contains(&FormatGroup::Media));
        ui.set_convert_other(groups.contains(&FormatGroup::Other));
    }

    #[test]
    fn picker_edits_only_selected_field_and_keeps_drafts_on_cancellation() {
        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        ui.set_convert_input_dir("原始输入".into());
        ui.set_convert_output_dir("原始输出".into());
        let pick_output = Rc::new(Cell::new(false));
        let select = pick_output.clone();
        wire_converter_with(
            &ui,
            &state,
            move |_, _, current| match current {
                "原始输入" => Some("新输入".into()),
                "原始输出" if select.get() => Some("新输出".into()),
                _ => None,
            },
            || false,
            |_| {},
        );
        ui.invoke_convert_choose_input();
        ui.invoke_convert_choose_output();
        assert_eq!(ui.get_convert_input_dir().as_str(), "新输入");
        assert_eq!(ui.get_convert_output_dir().as_str(), "原始输出");
        pick_output.set(true);
        ui.invoke_convert_choose_output();
        assert_eq!(ui.get_convert_input_dir().as_str(), "新输入");
        assert_eq!(ui.get_convert_output_dir().as_str(), "新输出");
    }

    #[test]
    fn dispatched_readiness_checks_restored_root_or_default_without_crossing_them() {
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("document.asset"), "").unwrap();
        state.borrow_mut().asset_checks.root = Some(Arc::from(root.path()));
        ui.set_convert_runtime_dir(root.path().display().to_string().into());
        ui.set_convert_runtime_confirmed(true);
        select_formats(&ui, &[FormatGroup::Pdf]);
        let (publish, messages) = mpsc::channel();
        let tx = publish.clone();
        let job = dispatch_readiness(
            &ui,
            &state,
            |groups, runtime| {
                if groups == [FormatGroup::Pdf].as_slice()
                    && runtime.join("document.asset").is_file()
                {
                    Ok(())
                } else {
                    Err("当前运行目录缺少文档组件".into())
                }
            },
            |_| Err("不应回退默认目录".into()),
            move |event| tx.send(event).unwrap(),
        )
        .unwrap();
        let generation = state.borrow().convert_readiness_generation;
        assert!(!ui.get_convert_ready());
        job.join().unwrap();
        assert!(matches!(messages.try_recv().unwrap(), Event::Status(text)
            if text == format!("CONVERTER_READINESS|{generation}|1|已安装组件就绪，可离线使用")));

        select_formats(&ui, &[FormatGroup::Media]);
        state.borrow_mut().asset_checks.root = None;
        let default_root = root.path().to_path_buf();
        dispatch_readiness(
            &ui,
            &state,
            |_, _| panic!("默认检查没有迁移目录"),
            move |groups| {
                assert_eq!(groups, [FormatGroup::Media].as_slice());
                if default_root.join("audio.asset").is_file() {
                    Ok(())
                } else {
                    Err("缺少转写组件".into())
                }
            },
            move |event| publish.send(event).unwrap(),
        )
        .unwrap()
        .join()
        .unwrap();
        assert!(matches!(messages.try_recv().unwrap(), Event::Status(text)
            if text == format!("CONVERTER_READINESS|{}|0|缺少转写组件", generation + 1)));
    }

    #[test]
    fn stopping_during_background_preflight_never_announces_ready() {
        let input = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        ui.set_convert_input_dir(input.path().display().to_string().into());
        ui.set_convert_output_dir(output.path().display().to_string().into());
        ui.set_convert_timeout_secs("1".into());
        ui.set_convert_ready(true);
        select_formats(&ui, &[FormatGroup::Pdf]);
        let pending = Rc::new(RefCell::new(None));
        let enqueue = pending.clone();
        wire_converter_with(
            &ui,
            &state,
            |_, _, _| None,
            || false,
            move |job| {
                let _ = enqueue.replace(Some(job));
            },
        );
        ui.invoke_convert_start();
        let (checking, entered) = mpsc::channel();
        let (finish, can_finish) = mpsc::channel();
        let (publish, messages) = mpsc::channel();
        let job = spawn_preflight(
            pending.take().unwrap(),
            move |groups, _| {
                assert_eq!(groups, [FormatGroup::Pdf].as_slice());
                checking.send(()).unwrap();
                can_finish.recv().map_err(|_| "检查中断".into())
            },
            move |event| publish.send(event).unwrap(),
        );
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(ui.get_convert_preparing() && !ui.get_busy());
        ui.invoke_convert_stop();
        assert!(ui.get_convert_status().contains("取消启动前检查"));
        finish.send(()).unwrap();
        job.join().unwrap();
        let generation = state.borrow().convert_preflight_generation;
        assert!(matches!(messages.try_recv().unwrap(), Event::Status(text)
            if text == format!("CONVERTER_PREFLIGHT|{generation}|0|用户取消检查")));
    }

    #[test]
    fn logs_distinguish_cancelled_preflight_from_redacted_component_failure() {
        use super::super::tests::record_gui_logs;
        let input = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let options = markdown::Options {
            input_dir: input.path().into(),
            output_dir: output.path().into(),
            flat: false,
            groups: vec![FormatGroup::Pdf],
            timeout_secs: 1,
        };
        let cancelled = AtomicBool::new(true);
        let (text, records) = record_gui_logs(|| {
            preflight(11, &options, &cancelled, |_| panic!("取消后不执行资产检查"))
        });
        assert!(text.ends_with("|0|用户取消检查"));
        let completed = records
            .iter()
            .find(|record| {
                record
                    .fields
                    .get("event")
                    .is_some_and(|name| name == "markdown_preflight_completed")
            })
            .unwrap();
        assert_eq!(completed.level, tracing::Level::INFO);
        assert_eq!(completed.fields["cancelled"], "true");
        assert!(records
            .iter()
            .all(|record| record.level != tracing::Level::ERROR));

        let (_, records) = record_gui_logs(|| {
            preflight(12, &options, &AtomicBool::new(false), |_| {
                Err("资产校验失败 password: private-value".into())
            })
        });
        let failure = records
            .iter()
            .find(|record| {
                record
                    .fields
                    .get("event")
                    .is_some_and(|name| name == "markdown_preflight_failed")
            })
            .unwrap();
        assert_eq!(failure.level, tracing::Level::ERROR);
        assert_eq!(failure.fields["task_started"], "false");
        assert!(failure.fields["reason"].contains("资产校验失败"));
        assert!(records
            .iter()
            .flat_map(|record| record.fields.values())
            .all(|value| !value.contains("private-value")));
    }

    #[test]
    fn opening_converter_during_another_file_task_defers_the_selected_check() {
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        ui.set_active_page(PageKey::MarkdownConverter);
        ui.set_convert_runtime_dir("runtime".into());
        ui.set_convert_runtime_confirmed(true);
        select_formats(&ui, &[FormatGroup::Pdf]);
        ui.set_busy(true);
        assert!(prepare_readiness(&ui, &state).is_none());
        assert!(state.borrow().convert_readiness_missed);
        ui.set_busy(false);
        assert_eq!(
            prepare_readiness(&ui, &state).unwrap().group,
            FormatGroup::Pdf
        );
        assert!(!state.borrow().convert_readiness_missed);

        state.borrow_mut().runtime = RuntimeMode::MarkdownConverter;
        ui.set_busy(true);
        assert!(prepare_readiness(&ui, &state).is_none());
        assert!(!state.borrow().convert_readiness_missed);
    }

    #[test]
    fn readiness_permissions_follow_the_current_runtime_and_filter() {
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        ui.set_convert_runtime_dir("".into());
        ui.set_convert_runtime_confirmed(true);
        ui.set_convert_ready(true);
        ui.set_convert_runtime_saving(true);
        assert!(prepare_readiness(&ui, &state).is_none());
        assert!(ui.get_convert_ready());

        ui.set_convert_runtime_saving(false);
        state.borrow_mut().asset_checks.convert_active = Some(1);
        state.borrow_mut().convert_readiness_missed = true;
        assert!(prepare_readiness(&ui, &state).is_none());
        assert!(!ui.get_convert_ready());
        assert!(!ui.get_convert_runtime_confirmed());
        assert_eq!(state.borrow().asset_checks.convert_active, None);
        assert!(!state.borrow().convert_readiness_missed);
        assert!(ui.get_convert_status().contains("基础资产"));

        ui.set_convert_runtime_dir("runtime".into());
        ui.set_convert_runtime_confirmed(true);
        select_formats(&ui, &[FormatGroup::Media, FormatGroup::Other]);
        state.borrow_mut().asset_checks.root = Some(Arc::from(Path::new("restored")));
        let next = prepare_readiness(&ui, &state).unwrap();
        let status = next.check(|group, root| {
            assert_eq!(group, FormatGroup::Other);
            assert_eq!(root, Some(Path::new("restored")));
            Err("缺少文档组件".into())
        });
        assert!(status.ends_with("|0|缺少文档组件"));
        assert!(prepare_readiness(&ui, &state).is_none());
        assert!(!ui.get_convert_ready());

        ui.set_convert_other(false);
        let media = prepare_readiness(&ui, &state).unwrap();
        assert_ne!(
            state.borrow().asset_checks.convert_pending[0],
            Some(media.generation)
        );
    }

    #[test]
    fn conversion_start_validates_then_uses_fresh_preflight_state() {
        let ui = model();
        let state = Rc::new(RefCell::new(super::super::run::initial_state()));
        let exit_paused = Rc::new(Cell::new(true));
        let exit = exit_paused.clone();
        let pending = Rc::new(RefCell::new(Vec::new()));
        let enqueue = pending.clone();
        wire_converter_with(
            &ui,
            &state,
            |_, _, _| None,
            move || exit.get(),
            move |job| enqueue.borrow_mut().push(job),
        );
        ui.set_convert_ready(true);
        ui.set_convert_timeout_secs("0".into());
        select_formats(&ui, &[]);
        ui.invoke_convert_timeout_edited();
        assert!(ui.get_convert_timeout_error().contains("大于 0"));
        ui.invoke_convert_start();
        assert!(ui.get_error_text().is_empty());
        exit_paused.set(false);
        ui.invoke_convert_start();
        assert!(ui.get_error_text().contains("大于 0"));
        assert!(!ui.get_convert_preparing());
        assert!(pending.borrow().is_empty());

        ui.set_convert_timeout_secs("2".into());
        ui.invoke_convert_timeout_edited();
        assert!(ui.get_convert_timeout_error().is_empty());
        ui.invoke_convert_start();
        assert_eq!(ui.get_error_text().as_str(), "至少选择一种转换类型");

        ui.set_convert_input_dir("input".into());
        ui.set_convert_output_dir("out".into());
        select_formats(&ui, &[FormatGroup::Pdf, FormatGroup::Office]);
        ui.set_convert_flat(true);
        ui.set_ready(true);
        ui.set_notice_text("上次转换成功".into());
        state.borrow_mut().convert_readiness_missed = true;
        ui.invoke_convert_start();
        let (generation, options, cancel) = pending.borrow_mut().pop().unwrap();
        assert_eq!(options.groups, [FormatGroup::Pdf, FormatGroup::Office]);
        assert_eq!(options.input_dir, Path::new("input"));
        assert_eq!(options.output_dir, Path::new("out"));
        assert!(options.flat);
        assert!(!ui.get_ready());
        assert!(ui.get_error_text().is_empty() && ui.get_notice_text().is_empty());
        assert!(ui.get_convert_preparing());
        assert!(ui.get_convert_status().contains("输入输出目录"));
        assert_eq!(state.borrow().convert_preflight_generation, generation);
        assert!(!state.borrow().convert_readiness_missed);
        ui.invoke_convert_start();
        assert!(pending.borrow().is_empty());
        assert_eq!(state.borrow().convert_preflight_generation, generation);

        ui.invoke_convert_stop();
        assert!(ui.get_convert_status().contains("启动前检查"));
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn launch_discards_previous_details_and_preserves_the_same_cancellation() {
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        ui.set_convert_detail_text("上次失败".into());
        ui.set_convert_detail_open(true);
        ui.set_convert_progress(1.0);
        ui.set_convert_preparing(true);
        ui.set_paused(true);
        state.borrow_mut().convert_current = "old.md".into();
        state.borrow_mut().convert_counts.completed = 4;
        let cancel = Arc::new(AtomicBool::new(true));
        state.borrow_mut().convert_cancel = Some(Arc::clone(&cancel));

        let active_cancel = enter_conversion(&ui, &state);
        assert!(active_cancel.load(Ordering::Acquire));
        assert!(ui.get_busy());
        assert!(!ui.get_convert_preparing());
        assert!(!ui.get_paused() && !ui.get_convert_detail_open());
        assert!(ui.get_convert_detail_text().is_empty());
        assert_eq!(ui.get_convert_progress(), -1.0);
        assert_eq!(ui.get_convert_progress_note().as_str(), "正在扫描");
        assert!(state.borrow().runtime == RuntimeMode::MarkdownConverter);
        assert_eq!(state.borrow().convert_counts.completed, 0);
        assert!(state.borrow().convert_current.is_empty());
        assert!(state.borrow().convert_pending_options.is_none());
        show_stop(&ui, false);
        assert!(ui.get_convert_status().contains("等待当前操作安全结束"));
    }

    #[test]
    fn conversion_worker_reports_progress_before_the_cancelled_summary() {
        let ui = model();
        let state = RefCell::new(super::super::run::initial_state());
        state.borrow_mut().convert_cancel = Some(Arc::new(AtomicBool::new(true)));
        let (publish, receiver) = mpsc::channel();
        dispatch_conversion(
            &ui,
            &state,
            markdown::Options {
                input_dir: "input".into(),
                output_dir: "output".into(),
                flat: false,
                groups: vec![FormatGroup::Pdf],
                timeout_secs: 1,
            },
            move |event| {
                let open = !matches!(event, Event::MdDone(_));
                publish.send(event).unwrap();
                open
            },
            |_, cancel, emit| {
                assert!(cancel.load(Ordering::Acquire));
                emit(markdown::Event::FileCancelled {
                    relative: "unfinished.md".into(),
                });
                Ok(markdown::Summary {
                    stopped: true,
                    ..markdown::Summary::default()
                })
            },
        )
        .join()
        .unwrap();
        let events: Vec<_> = receiver.try_iter().collect();
        assert!(
            matches!(events.as_slice(), [Event::Status(file), Event::MdDone(summary)]
            if file.ends_with("|unfinished.md") && summary == "CONVERTER_DONE|0|0|0|0|0|1|0|0|0")
        );
    }

    #[test]
    fn converter_stop_does_not_cancel_another_tools_work() {
        let state = RefCell::new(super::super::run::initial_state());
        let control = Arc::new(super::super::Control::default());
        state.borrow_mut().control = Some(Arc::clone(&control));
        stop_conversion(None, &state);
        assert!(!control.is_cancelled());
    }

    #[test]
    fn mixed_formats_use_document_readiness_without_requiring_audio() {
        let group = |groups: Vec<_>| readiness_group(groups.into_iter(), "assets", true);
        assert_eq!(
            group(vec![FormatGroup::Media, FormatGroup::Other]),
            Ok(FormatGroup::Other)
        );
        assert_eq!(
            group(vec![FormatGroup::Images, FormatGroup::Media]),
            Ok(FormatGroup::Images)
        );
        assert_eq!(group(vec![FormatGroup::Media]), Ok(FormatGroup::Media));
        assert_eq!(group(vec![]), Err("至少选择一种转换类型"));
        assert!(readiness_group([FormatGroup::Pdf].into_iter(), " ", true)
            .unwrap_err()
            .contains("基础资产"));
        assert!(
            readiness_group([FormatGroup::Pdf].into_iter(), "assets", false)
                .unwrap_err()
                .contains("检查已安装组件")
        );
    }

    #[test]
    fn readiness_reuses_pending_check_for_the_selected_scenario() {
        let mut checks = AssetChecks::default();
        let mut generation = 12;
        let document = next_readiness(&mut checks, &mut generation, FormatGroup::Pdf)
            .unwrap()
            .0;
        assert!(next_readiness(&mut checks, &mut generation, FormatGroup::Images).is_none());
        let media = next_readiness(&mut checks, &mut generation, FormatGroup::Media)
            .unwrap()
            .0;
        assert_ne!(document, media);
        assert_eq!(checks.convert_active, Some(media));
        assert!(next_readiness(&mut checks, &mut generation, FormatGroup::Office).is_none());
        assert_eq!(checks.convert_active, Some(document));
        assert_eq!(generation, media);
    }

    #[test]
    fn readiness_reports_component_failures_and_recovers_from_panics() {
        assert_eq!(
            readiness_status(3, || Ok(())),
            (
                true,
                "CONVERTER_READINESS|3|1|已安装组件就绪，可离线使用".to_owned()
            )
        );
        assert_eq!(
            readiness_status(4, || Err("缺少音频资产".into())),
            (false, "CONVERTER_READINESS|4|0|缺少音频资产".to_owned())
        );
        assert_eq!(
            readiness_status(5, || panic!("内部故障详情")),
            (
                false,
                "CONVERTER_READINESS|5|0|转 Markdown 组件检查意外退出，请重试".to_owned()
            )
        );
    }

    #[test]
    fn preflight_blocks_invalid_paths_before_touching_components() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, b"not a directory").unwrap();
        let dir = temp.path().to_path_buf();
        let missing = dir.join("missing");
        for (input_dir, output_dir, message) in [
            (missing.clone(), dir.clone(), "输入路径无效：无法检查目录"),
            (file.clone(), dir.clone(), "输入路径无效：不是目录"),
            (dir.clone(), missing, "输出路径无效：无法检查目录"),
            (dir.clone(), file, "输出路径无效：不是目录"),
            (dir.clone(), dir.join("."), "输入与输出目录不能相同"),
        ] {
            let options = markdown::Options {
                input_dir,
                output_dir,
                flat: false,
                groups: vec![FormatGroup::Pdf],
                timeout_secs: 1,
            };
            let touched = std::cell::Cell::new(false);
            let text = preflight(7, &options, &AtomicBool::new(false), |_| {
                touched.set(true);
                Ok(())
            });
            assert!(
                text.starts_with(&format!("CONVERTER_PREFLIGHT|7|0|{message}")),
                "{text}"
            );
            assert!(!touched.get());
        }
    }

    #[test]
    fn preflight_rechecks_cancel_after_readiness_and_never_leaks_panics() {
        let input = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let options = markdown::Options {
            input_dir: input.path().into(),
            output_dir: output.path().into(),
            flat: false,
            groups: vec![FormatGroup::Media],
            timeout_secs: 1,
        };
        let cancel = AtomicBool::new(false);
        assert_eq!(
            preflight(9, &options, &cancel, |groups| {
                assert_eq!(groups, [FormatGroup::Media].as_slice());
                Ok(())
            }),
            "CONVERTER_PREFLIGHT|9|1|"
        );
        assert_eq!(
            preflight(10, &options, &cancel, |_| Err("音频资产未安装".into())),
            "CONVERTER_PREFLIGHT|10|0|音频资产未安装",
        );
        assert_eq!(
            preflight(11, &options, &cancel, |_| panic!("内部故障详情")),
            "CONVERTER_PREFLIGHT|11|0|转 Markdown 开始前检查意外退出，请重试",
        );
        assert_eq!(
            preflight(12, &options, &cancel, |_| {
                cancel.store(true, Ordering::Release);
                Ok(())
            }),
            "CONVERTER_PREFLIGHT|12|0|用户取消检查"
        );
        assert_eq!(
            preflight(13, &options, &cancel, |_| Ok(())),
            "CONVERTER_PREFLIGHT|13|0|用户取消检查",
        );
    }

    #[test]
    fn conversion_protocol_preserves_partial_and_cancelled_outcomes() {
        let relative = PathBuf::from("音频.md");
        let events = [
            (markdown::Event::Started { total: 8 }, "CONVERTER_STARTED|8"),
            (
                markdown::Event::FileStarted {
                    relative: relative.clone(),
                    index: 7,
                    total: 8,
                    timeout_secs: 60,
                },
                "CONVERTER_FILE_STARTED|7|8|60|音频.md",
            ),
            (
                markdown::Event::FileFinished {
                    relative: relative.clone(),
                    partial: true,
                    success: false,
                    fast: false,
                    message: "解码|超时".into(),
                },
                "CONVERTER_FILE_FINISHED|1|0|0|音频.md|解码／超时",
            ),
            (
                markdown::Event::FileCancelled { relative },
                "CONVERTER_FILE_CANCELLED|音频.md",
            ),
            (
                markdown::Event::Log("原始提示|详情".into()),
                "CONVERTER_LOG|原始提示|详情",
            ),
        ];
        for (event, text) in events {
            assert_eq!(conversion_event(event), text);
        }

        assert_eq!(
            conversion_worker(|| Ok(markdown::Summary {
                success: 1,
                partial: 2,
                failed: 3,
                skipped_existing: 4,
                skipped_duplicate: 5,
                stopped: true,
                ..markdown::Summary::default()
            })),
            "CONVERTER_DONE|1|2|3|4|5|1|0|0|0"
        );
        assert_eq!(
            conversion_worker(|| Err("磁盘不可访问".into())),
            "CONVERTER_FAIL|磁盘不可访问"
        );
        assert_eq!(
            conversion_worker(|| panic!("内部故障详情")),
            "CONVERTER_FAIL|转 Markdown 后台任务意外退出；已完成的输出保留"
        );
    }
}
