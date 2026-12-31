use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::Duration;

use super::formats::{file_groups, supported_formats, FormatGroup};
use super::media::convert_media;
use super::output::write_new_markdown_cancelable;
use super::scan::{check_paths, check_single_format, scan_cancelable, Item, ScanProgress};
use crate::markdown_document;
use jchtools_assets::runtime_assets;

#[cfg(test)]
use crate::engine_tests::{ensure_document_notice, runtime_dir};
#[cfg(not(test))]
use runtime_assets::{ensure_document_notice, runtime_dir};

#[derive(Clone, Debug)]
pub struct Options {
    pub input: PathBuf,
    pub(super) batch: Option<BatchOptions>,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug)]
pub(super) struct BatchOptions {
    output_dir: PathBuf,
    flat: bool,
    groups: Vec<FormatGroup>,
}

impl Options {
    pub fn file(input: PathBuf, timeout_secs: u64) -> Self {
        Self {
            input,
            batch: None,
            timeout_secs,
        }
    }

    pub fn directory(
        input: PathBuf,
        output_dir: PathBuf,
        flat: bool,
        groups: Vec<FormatGroup>,
        timeout_secs: u64,
    ) -> Self {
        Self {
            input,
            batch: Some(BatchOptions {
                output_dir,
                flat,
                groups,
            }),
            timeout_secs,
        }
    }

    pub fn groups(&self) -> Result<&[FormatGroup], &'static str> {
        match &self.batch {
            Some(batch) if batch.groups.is_empty() => Err("至少选择一组文件类型"),
            Some(batch) => Ok(&batch.groups),
            None => file_groups(&self.input),
        }
    }

    pub fn output_dir(&self) -> &Path {
        match &self.batch {
            Some(batch) => &batch.output_dir,
            None => self.input.parent().unwrap_or_else(|| Path::new(".")),
        }
    }

    pub fn flat(&self) -> bool {
        self.batch.as_ref().is_some_and(|batch| batch.flat)
    }
}

#[derive(Clone, Debug)]
pub enum Event {
    Scan(ScanProgress),
    Started {
        total: usize,
    },
    FileStarted {
        relative: PathBuf,
        /// 全批次位置（从 1 起）：包括扫描阶段已跳过或失败的文件及当前文件。
        index: usize,
        total: usize,
        timeout_secs: u64,
    },
    FileFinished {
        relative: PathBuf,
        success: bool,
        partial: bool,
        fast: bool,
        message: String,
    },
    FileUnconfirmed {
        relative: PathBuf,
        message: String,
    },
    FileCancelled {
        relative: PathBuf,
    },
    Log(String),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Summary {
    pub success: usize,
    pub partial: usize,
    pub fast: usize,
    pub failed: usize,
    pub skipped_existing: usize,
    pub skipped_duplicate: usize,
    pub stopped: bool,
    pub request_unconfirmed: bool,
    pub not_started: usize,
}

pub fn readiness() -> Result<(), String> {
    platform_preflight()?;
    document_ready(&runtime_dir()?)
}

fn document_ready(root: &Path) -> Result<(), String> {
    runtime_assets::validate_runtime_dir(root).and_then(|()| ensure_document_notice())
}

/// 默认格式筛选包含 Media；缺少可选音频不能阻断文档/图片批次。
pub fn readiness_for_groups(groups: &[FormatGroup]) -> Result<(), String> {
    platform_preflight()?;
    if groups.is_empty() {
        return Ok(());
    }
    ready_formats(groups, &runtime_dir()?, &AtomicBool::new(false)).map(|_| ())
}

pub fn readiness_for_input(options: &Options, cancel: &AtomicBool) -> Result<(), String> {
    let groups = options.groups()?;
    platform_preflight()?;
    let supported = ready_formats(groups, &runtime_dir()?, cancel)?;
    check_single_format(options, &supported)
}

/// 使用 GUI 已恢复的生效目录，不再读取或迁移来源配置。
pub fn readiness_for_groups_at(groups: &[FormatGroup], runtime: &Path) -> Result<(), String> {
    platform_preflight()?;
    ready_formats(groups, runtime, &AtomicBool::new(false)).map(|_| ())
}

fn ready_formats(
    groups: &[FormatGroup],
    runtime: &Path,
    cancel: &AtomicBool,
) -> Result<std::collections::BTreeSet<String>, String> {
    check_readiness_for_groups(groups, runtime, cancel)?;
    supported_formats(runtime, groups, cancel)
}

fn check_readiness_for_groups(
    groups: &[FormatGroup],
    runtime: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let check_protocol = |command| {
        crate::engine::check_capabilities(runtime, command, Duration::from_secs(15), cancel)
    };
    if groups.iter().any(|group| *group != FormatGroup::Media) {
        document_ready(runtime)
            .and_then(|()| check_protocol("extract"))
            .map_err(|error| format!("文档转换组件未就绪：{error}"))
    } else if groups.contains(&FormatGroup::Media) {
        runtime_assets::validate_media_at(runtime)
            .and_then(|()| check_protocol("transcribe"))
            .map_err(|error| format!("媒体转写组件未就绪：{error}"))
    } else {
        Ok(())
    }
}

/// 转换页的就绪门槛（XB-19 场景独立）：文档或媒体任一场景就绪即允许开始任务，
/// 让纯媒体环境（缺文档模型）与纯文档环境（缺媒体模型）都能进入转换页；
/// 本次任务所选分组的精确检查在 [`run`] 启动前执行。
pub fn page_readiness() -> Result<(), String> {
    platform_preflight()?;
    let root = runtime_dir().map_err(|error| format!("文档与媒体组件均未就绪：{error}"))?;
    let cancel = AtomicBool::new(false);
    let Err(document_error) = readiness_for_groups_at(&[FormatGroup::Other], &root) else {
        return Ok(());
    };
    check_readiness_for_groups(&[FormatGroup::Media], &root, &cancel)
        .map_err(|media_error| format!("文档与媒体组件均未就绪：{document_error}；{media_error}"))
}

pub fn run(
    options: &Options,
    cancel: &AtomicBool,
    mut events: impl FnMut(Event),
) -> Result<Summary, String> {
    let span = jchtools_foundation::logging::operation_span("markdown", "convert_batch");
    let _entered = span.enter();
    let started = std::time::Instant::now();
    let mut stage = "options";
    let groups = options.groups();
    tracing::info!(
        event = "markdown_batch_started",
        input = %options.input.display(),
        output_dir = %options.output_dir().display(),
        single_file = options.batch.is_none(),
        group_count = groups.map_or(0, <[FormatGroup]>::len),
        timeout_secs = options.timeout_secs,
        "转Markdown任务开始"
    );
    let result = (|| {
        if options.timeout_secs == 0 {
            return Err("单文件超时必须为正整秒".to_string());
        }
        let groups = groups?;
        if cancel.load(AtomicOrdering::Acquire) {
            events(Event::Started { total: 0 });
            return Ok(Summary {
                stopped: true,
                ..Summary::default()
            });
        }
        stage = "path_preflight";
        check_paths(options)?;
        stage = "runtime_assets";
        platform_preflight()?;
        let runtime_dir = runtime_dir()?;
        stage = "formats_request_boundary";
        let supported = match ready_formats(groups, &runtime_dir, cancel) {
            Ok(supported) => supported,
            Err(message)
                if cancel.load(AtomicOrdering::Acquire) && confirmed_cancellation(&message) =>
            {
                events(Event::Started { total: 0 });
                events(Event::Log("已停止：格式查询期间未开始转换".to_string()));
                return Ok(Summary {
                    stopped: true,
                    ..Summary::default()
                });
            }
            Err(error) => return Err(error),
        };
        stage = "input_scan";
        let plan = match scan_cancelable(options, &supported, cancel, |progress| {
            events(Event::Scan(progress));
        }) {
            Ok(plan) => plan,
            Err(error) if error == "扫描已取消" => {
                events(Event::Started { total: 0 });
                events(Event::Log("已停止：扫描期间未开始转换".to_string()));
                return Ok(Summary {
                    stopped: true,
                    ..Summary::default()
                });
            }
            Err(error) => return Err(error),
        };
        let total = plan.items.len()
            + plan.summary.skipped_existing
            + plan.summary.skipped_duplicate
            + plan.scan_failures.len();
        tracing::info!(
            event = "markdown_batch_planned",
            component = "markdown",
            planned_files = plan.items.len(),
            scan_failure_count = plan.scan_failures.len(),
            total,
            skipped_existing = plan.summary.skipped_existing,
            skipped_duplicate = plan.summary.skipped_duplicate,
            "转 Markdown 批次开始"
        );
        // T-22/U-03：已有结果、重名跳过及扫描失败均已终态，后续文件位置必须
        // 与包含这些项的 total 同口径，不能重新从待转换列表的第 1 项计数。
        let initially_finished = total - plan.items.len();
        events(Event::Started { total });
        // S4-03/T-24：扫描期已定的单文件失败先逐条呈现（文件 + 阶段 + 原因，
        // 与转换失败同一事件格式），统计随 plan.summary 带入；不中止批次。
        for (relative, message) in &plan.scan_failures {
            tracing::warn!(
                event = "markdown_file_failed", file = %jchtools_foundation::logging::safe_error(&relative.to_string_lossy()),
                stage = "scan_output_plan", error_type = "output_plan", elapsed_ms = 0u64,
                "转换单文件失败"
            );
            events(Event::FileFinished {
                relative: relative.clone(),
                success: false,
                partial: false,
                fast: false,
                message: message.clone(),
            });
        }
        let mut summary = plan.summary;
        let output_root = plan.output_root;
        // 文档和媒体逐文件提交到会话共享引擎；批次不拥有引擎生命周期。
        stage = "convert_files";
        for (index, item) in plan.items.iter().enumerate() {
            if cancel.load(AtomicOrdering::Acquire) {
                summary.stopped = true;
                summary.not_started = plan.items.len() - index;
                events(Event::Log("已停止：当前文件之外不再开始转换".to_string()));
                break;
            }
            if !convert_one_item(
                &ConvertEnv {
                    options,
                    runtime_dir: &runtime_dir,
                    output_root: &output_root,
                    cancel,
                },
                item,
                &ItemProgress {
                    index,
                    initially_finished,
                    total,
                },
                &mut summary,
                &mut events,
            ) {
                summary.not_started = plan.items.len() - index - 1;
                break;
            }
        }
        tracing::info!(
            event = "markdown_batch_summary",
            success = summary.success,
            partial = summary.partial,
            fast = summary.fast,
            failed = summary.failed,
            skipped_existing = summary.skipped_existing,
            skipped_duplicate = summary.skipped_duplicate,
            stopped = summary.stopped,
            request_unconfirmed = summary.request_unconfirmed,
            not_started = summary.not_started,
            "转 Markdown 批次结束"
        );
        Ok(summary)
    })();
    if let Ok(summary) = &result {
        tracing::info!(
            event = "markdown_batch_completed",
            outcome = if summary.request_unconfirmed {
                "request_unconfirmed"
            } else if summary.stopped {
                "cancelled"
            } else if summary.failed > 0 {
                "with_failures"
            } else if summary.partial > 0 {
                "partial_extraction"
            } else if summary.fast > 0 {
                "fast_extraction"
            } else {
                "success"
            },
            component = "markdown",
            stage,
            skipped_existing = summary.skipped_existing,
            skipped_duplicate = summary.skipped_duplicate,
            stopped = summary.stopped,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            success = summary.success,
            partial = summary.partial,
            fast = summary.fast,
            failed = summary.failed,
            not_started = summary.not_started,
            "转Markdown任务结束"
        );
    } else {
        tracing::error!(
            event = "markdown_batch_failed",
            stage,
            elapsed_ms = jchtools_foundation::logging::elapsed_ms(started),
            error_type = "conversion_batch_boundary",
            cancel_requested = cancel.load(AtomicOrdering::Acquire),
            "转Markdown任务失败"
        );
    }
    result
}

/// 单文件转换的共享环境：批级配置、运行目录、输出根与取消源。
struct ConvertEnv<'a> {
    options: &'a Options,
    runtime_dir: &'a Path,
    output_root: &'a Path,
    cancel: &'a AtomicBool,
}

/// 批次内单文件的进度口径：批次序号、进入本文件前已完成数与批次总数。
struct ItemProgress {
    index: usize,
    initially_finished: usize,
    total: usize,
}

/// 批次内单个文件的转换：span 建立、媒体/文档转换分派、写盘与三种结果分类
/// （partial/success、cancelled、failed）。Event 发送顺序为
/// FileStarted → 转换 → FileFinished/FileCancelled。返回 `false` 表示批次
/// 应停止（处理前已停止、当前文件已取消或同场景未确认结束），`true` 表示
/// 继续处理后续文件。
fn convert_one_item(
    env: &ConvertEnv<'_>,
    item: &Item,
    progress: &ItemProgress,
    summary: &mut Summary,
    events: &mut dyn FnMut(Event),
) -> bool {
    let &ConvertEnv {
        options,
        runtime_dir,
        output_root,
        cancel,
    } = env;
    let &ItemProgress {
        index,
        initially_finished,
        total,
    } = progress;
    let file_span = tracing::info_span!("markdown_file", file_index = index + 1,
    file = %jchtools_foundation::logging::safe_error(&item.relative.to_string_lossy()));
    let _file_entered = file_span.enter();
    let file_started = std::time::Instant::now();
    let mut file_stage = if item.is_media {
        "transcribe_boundary"
    } else {
        "extract_boundary"
    };
    tracing::debug!(
        event = "markdown_file_started",
        media = item.is_media,
        timeout_secs = options.timeout_secs,
        "转换单文件开始"
    );
    events(Event::FileStarted {
        relative: item.relative.clone(),
        index: initially_finished + index + 1,
        total,
        timeout_secs: options.timeout_secs,
    });
    // F21/T-29：单文件预算从进入该文件起算。
    let deadline = markdown_document::Deadline::new(Duration::from_secs(options.timeout_secs));
    let media_dir = &item.media_dir;
    let outcome = if item.is_media {
        convert_media(&item.source, runtime_dir, &deadline, cancel).map(|markdown| {
            markdown_document::DocumentOutput {
                markdown,
                warnings: Vec::new(),
                fast_warnings: 0,
                media: Vec::new(),
            }
        })
    } else {
        // 零配置（2026-10-04 跨仓接口改造）：不探测页数、不传 mode；页数
        // 自动分流内化引擎，auto_mode 与真正的内容提取失败分别呈现。
        markdown_document::convert_cancelable(
            &item.source,
            runtime_dir,
            media_dir,
            &deadline,
            cancel,
        )
    };
    let outcome = outcome.and_then(|document| {
        file_stage = "output_write";
        write_new_markdown_cancelable(
            output_root,
            &item.target,
            &document.markdown,
            &document.media,
            &deadline,
            cancel,
        )?;
        Ok(document)
    });
    match outcome {
        Ok(document) => {
            let warnings = document.warnings;
            let fast = document.fast_warnings > 0;
            let partial = warnings.len() > document.fast_warnings;
            if partial {
                tracing::warn!(
                    event = "markdown_file_partial",
                    file = %jchtools_foundation::logging::safe_error(&item.relative.to_string_lossy()),
                    warning_count = warnings.len(),
                    "转换部分内容未提取"
                );
                summary.partial += 1;
            } else if fast {
                summary.fast += 1;
            } else {
                summary.success += 1;
            }
            tracing::debug!(
                event = "markdown_file_completed",
                partial,
                fast,
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(file_started),
                warning_count = warnings.len(),
                "转换单文件完成"
            );
            events(Event::FileFinished {
                relative: item.relative.clone(),
                success: !partial && !fast,
                partial,
                fast,
                message: if fast {
                    let result = if partial {
                        "快速提取完成，但部分内容提取失败"
                    } else {
                        "快速提取完成"
                    };
                    format!(
                        "{result}：未进行布局识别、图片提取及图片 OCR。{}",
                        warnings.join("；")
                    )
                } else if partial {
                    format!("部分内容未提取：{}", warnings.join("；"))
                } else {
                    "转换成功".to_string()
                },
            });
        }
        Err(ref message)
            if cancel.load(AtomicOrdering::Acquire) && confirmed_cancellation(message) =>
        {
            tracing::info!(
                event = "markdown_file_cancelled",
                stage = file_stage,
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(file_started),
                "当前转换文件已取消"
            );
            events(Event::FileCancelled {
                relative: item.relative.clone(),
            });
            summary.stopped = true;
            return false;
        }
        Err(message) if scene_unconfirmed(&message) => {
            summary.request_unconfirmed = true;
            tracing::error!(
                event = "markdown_batch_scene_unconfirmed",
                stage = file_stage,
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(file_started),
                "共享 Xberg 场景未确认结束，停止本批次"
            );
            events(Event::FileUnconfirmed {
                relative: item.relative.clone(),
                message,
            });
            events(Event::Log(
                "共享 Xberg 场景未确认结束：未提交后续文件，请稍后重试".to_string(),
            ));
            return false;
        }
        Err(message) => {
            summary.failed += 1;
            // 转换错误可能来自引擎正文；只保留本地定义的分类和阶段。
            let category = if file_stage == "output_write" {
                "write_rejected"
            } else if message.starts_with("Xberg scene_busy：") {
                "scene_busy"
            } else if message.starts_with("Xberg 输出协议异常") {
                "invalid_document_response"
            } else if message.starts_with("Xberg 转录响应的 markdown 为空") {
                "empty_transcription"
            } else if message.starts_with("Xberg 共享接口")
                || message.starts_with("Xberg 媒体能力不匹配")
                || message.starts_with("Xberg 文档能力不匹配")
            {
                "incompatible_engine"
            } else if message.starts_with("输入文件不存在或不可读") {
                "input_unavailable"
            } else if message.starts_with("Xberg 运行目录不存在")
                || message.starts_with("Xberg 可执行文件不存在")
            {
                "engine_unavailable"
            } else {
                "engine_request_failed"
            };
            tracing::error!(
                event = "markdown_file_failed",
                stage = file_stage,
                error_type = category,
                elapsed_ms = jchtools_foundation::logging::elapsed_ms(file_started),
                "转换单文件失败"
            );
            events(Event::FileFinished {
                relative: item.relative.clone(),
                success: false,
                partial: false,
                fast: false,
                message,
            });
        }
    }
    true
}

/// T-29/XB-08：仅在原请求终态不明时停止批次。代理明确拒绝受理时，
/// 诊断中提到的“上一个请求”属于其他工作，当前文件按 T-24 计失败。
pub(super) fn scene_unconfirmed(message: &str) -> bool {
    if message.starts_with("Xberg scene_busy：") {
        return false;
    }
    message.starts_with("Xberg terminal_unknown：")
        || message.contains("该场景的上一个请求尚未确认结束")
        || message.contains("未返回请求终态")
        || (message.starts_with("Xberg 请求超时") && message.contains("未在 1 秒内"))
}

/// T-23/T-24：停止原子量不证明引擎已结束；只把明确确认的取消作为普通取消，
/// 取消接口失败、原请求未结束和其他实际错误仍需保留原诊断。
pub fn confirmed_cancellation(message: &str) -> bool {
    let message = message
        .strip_prefix("文档转换组件未就绪：")
        .or_else(|| message.strip_prefix("媒体转写组件未就绪："))
        .unwrap_or(message);
    let message = message
        .strip_prefix("Xberg 共享接口不可用：能力握手失败（不会启动备用引擎）：")
        .unwrap_or(message);
    matches!(message, "请求已取消" | "用户已取消初始化") || message.starts_with("Xberg cancelled：")
}

#[cfg(all(windows, not(test)))]
fn platform_info() -> Result<(u32, u32, u8, bool), String> {
    use windows_sys::Win32::System::SystemInformation::{OSVERSIONINFOEXW, OSVERSIONINFOW};

    #[link(name = "ntdll")]
    extern "system" {
        #[link_name = "RtlGetVersion"]
        fn rtl_get_version(info: *mut OSVERSIONINFOW) -> i32;
    }

    // SAFETY: OSVERSIONINFOEXW 是纯 C 结构；调用时指针有效，API 按声明的大小写入。
    let mut version: OSVERSIONINFOEXW = unsafe { std::mem::zeroed() };
    version.dwOSVersionInfoSize = u32::try_from(std::mem::size_of::<OSVERSIONINFOEXW>())
        .map_err(|_| "Windows 版本结构大小超出范围".to_string())?;
    // SAFETY: OSVERSIONINFOEXW 的起始布局与 API 所需的 OSVERSIONINFOW 相同。
    let status = unsafe { rtl_get_version((&raw mut version).cast::<OSVERSIONINFOW>()) };
    if status < 0 {
        return Err(format!("无法确认 Windows 版本（NTSTATUS {status:#x}）"));
    }
    Ok((
        version.dwMajorVersion,
        version.dwBuildNumber,
        version.wProductType,
        std::is_x86_feature_detected!("avx2"),
    ))
}

#[cfg(any(windows, test))]
fn platform_preflight() -> Result<(), String> {
    #[cfg(not(test))]
    let (major, build, product, avx2) = platform_info()?;
    // 离线测试只替换操作系统和 CPU 探测，仍走相同的支持范围判定。
    #[cfg(test)]
    let (major, build, product, avx2) = (10, 22_000, 1, true);
    check_platform(major, build, product, avx2)
}

#[cfg(any(windows, test))]
pub(super) fn check_platform(major: u32, build: u32, product: u8, avx2: bool) -> Result<(), String> {
    if major != 10 || build < 22_000 || product != 1 {
        return Err("转 Markdown 仅支持 Windows 11 x64".to_string());
    }
    if !avx2 {
        return Err("转 Markdown 需要支持 AVX2 的处理器".to_string());
    }
    Ok(())
}

#[cfg(not(any(windows, test)))]
fn platform_preflight() -> Result<(), String> {
    Err("转 Markdown 仅支持 Windows 11 x64".to_string())
}
