use super::appender::{
    fallback_directory, open_diagnostics, summarize_record, DeferredWriter, Guard, ObservedWriter,
    RetentionWait,
};
use super::format::{finish_record, header, quoted, DiagnosticEvent, DiagnosticFields};
use super::{elapsed_ms, report_stderr, safe_error, RECORD_LIMIT};
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use std::time::Instant;
use tracing::level_filters::LevelFilter;
use tracing_appender::non_blocking::{ErrorCounter, NonBlocking, NonBlockingBuilder};
use tracing_subscriber::fmt::{format::Writer, MakeWriter};

const GUI_QUEUE_LINES: usize = 1024;

pub(super) fn selected_level(value: Option<&str>) -> LevelFilter {
    match value.map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("info") => LevelFilter::INFO,
        Some(value) if value.eq_ignore_ascii_case("warning") => LevelFilter::WARN,
        Some(value) if value.eq_ignore_ascii_case("error") => LevelFilter::ERROR,
        _ => LevelFilter::DEBUG,
    }
}

// 启动阈值必须在安装订阅者前读取，安装后记录本次快照，避免再次查询。
pub(super) fn log_level_source(
    configured: &Result<String, std::env::VarError>,
    level: LevelFilter,
) {
    let state = match configured {
        Err(std::env::VarError::NotPresent) => "missing",
        Err(std::env::VarError::NotUnicode(_)) => "non_unicode",
        Ok(value) if value.is_empty() => "empty",
        Ok(value)
            if matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "error" | "warning" | "info" | "debug"
            ) =>
        {
            "configured"
        }
        Ok(_) => "invalid",
    };
    tracing::debug!(event = "log_level_selected", variable = "JCH_LOG_LEVEL", scope = "process", state,
        effective = %level, "已应用本次进程日志级别");
}

fn install_subscriber(dispatch: tracing::Dispatch) -> Option<()> {
    if tracing::dispatcher::set_global_default(dispatch).is_err() {
        report_stderr(format_args!(
            "event=diagnostic_init_failed stage=subscriber error_type=SubscriberConflict"
        ));
        return None;
    }
    install_panic_hook();
    Some(())
}

/// 与全局安装共用同一诊断层构建；测试以 scoped subscriber 复用而不重复安装全局默认。
pub(super) fn build_dispatch(
    writer: impl for<'a> MakeWriter<'a> + Send + Sync + 'static,
    dropped: ErrorCounter,
    level: LevelFilter,
    perf_writer: Option<NonBlocking>,
) -> tracing::Dispatch {
    use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt, Layer};
    // 阈值不能禁用 INFO 操作 span：WARN/ERROR 仍需关联 ID。
    // 不放宽 DEBUG/TRACE 细节阈值，不读取 RUST_LOG 或启用第三方正文。
    let filter = filter_fn(move |metadata| {
        (metadata.target().starts_with("jchtools")
            || metadata.target() == "JchTools"
            || metadata.target().starts_with("JchTools::")
            || metadata.target() == "jchocr"
            || metadata.target().starts_with("jchocr::"))
            && (*metadata.level() <= level
                || (metadata.is_span() && *metadata.level() <= tracing::Level::INFO))
    });
    let layer = tracing_subscriber::fmt::layer()
        .fmt_fields(DiagnosticFields)
        .event_format(DiagnosticEvent {
            dropped,
            reported_drops: AtomicUsize::new(0),
        })
        .with_ansi(false)
        .with_writer(writer)
        .with_filter(filter);
    #[cfg(feature = "perf-tracing")]
    {
        return match perf_writer {
            Some(writer) => tracing::Dispatch::new(
                tracing_subscriber::registry()
                    .with(layer)
                    .with(crate::perf::layer(writer)),
            ),
            None => tracing::Dispatch::new(tracing_subscriber::registry().with(layer)),
        };
    }
    #[cfg(not(feature = "perf-tracing"))]
    {
        let _ = perf_writer;
        tracing::Dispatch::new(tracing_subscriber::registry().with(layer))
    }
}

fn build_mode() -> &'static str {
    if cfg!(debug_assertions) {
        "debug-assertions-enabled"
    } else {
        "debug-assertions-disabled"
    }
}

/// 独立服务、代理和 CLI 保留同步打开日志的生命周期。
pub fn init(state_dir: &Path) -> Option<Guard> {
    init_at(Some(state_dir))
}

/// 在第一次业务调用前接入诊断；解析不出主目录时也尝试备用目录。
pub fn init_for_process() -> FlushOnDrop {
    let state = crate::app_paths::state_dir_unlogged();
    if let Some(guard) = init_at(state.as_deref().ok()) {
        hold_for_process(guard);
    }
    FlushOnDrop
}

fn init_at(state_dir: Option<&Path>) -> Option<Guard> {
    init_at_with(
        state_dir,
        fallback_directory,
        || std::env::var("JCH_LOG_LEVEL"),
        install_subscriber,
    )
    .map(|(guard, ())| guard)
}

pub(super) fn init_at_with<S>(
    state_dir: Option<&Path>,
    fallback: impl FnOnce(Option<&Path>) -> Option<PathBuf>,
    configured_level: impl FnOnce() -> Result<String, std::env::VarError>,
    install: impl FnOnce(tracing::Dispatch) -> Option<S>,
) -> Option<(Guard, S)> {
    let started = Instant::now();
    let (appender, removed, fallback_error) =
        open_diagnostics(state_dir, RetentionWait::Blocking, fallback)?;
    let directory = appender.directory.clone();
    let (writer, worker) = tracing_appender::non_blocking(ObservedWriter::new(appender));
    let workers = vec![worker];
    #[cfg(feature = "perf-tracing")]
    let mut workers = workers;
    #[cfg(feature = "perf-tracing")]
    let perf_writer = state_dir.and_then(crate::perf::appender).map(|appender| {
        let (writer, worker) = tracing_appender::non_blocking(appender);
        workers.push(worker);
        writer
    });
    let dropped = writer.error_counter();
    #[cfg(not(feature = "perf-tracing"))]
    let perf_writer = None;
    let configured = configured_level();
    let level = selected_level(configured.as_deref().ok());
    let subscription = install(build_dispatch(
        BoundedRecords(writer),
        dropped.clone(),
        level,
        perf_writer,
    ))?;
    let mode = build_mode();
    tracing::info!(component = "logging", event = "application_started", application = "JchTools", role = detect_role(), version = env!("CARGO_PKG_VERSION"), log_directory = %directory.display(), %level, mode, debug_assertions = cfg!(debug_assertions), elapsed_ms = elapsed_ms(started), "应用诊断日志已启动");
    log_level_source(&configured, level);
    if let Some(error) = fallback_error {
        tracing::warn!(component = "logging", event = "diagnostic_directory_fallback", stage = "primary", error_type = ?error.kind(), error_code = error.raw_os_error(), "主日志目录不可写，已使用用户级备用目录");
    }
    if removed > 0 {
        tracing::info!(
            component = "logging",
            event = "diagnostic_retention_completed",
            removed_count = removed,
            failed_count = 0_u64,
            "诊断日志保留期清理完成"
        );
    }
    if state_dir.is_none() {
        tracing::error!(
            component = "logging",
            event = "state_directory_failed",
            stage = "resolve",
            error_type = "state_directory_unavailable",
            "无法定位状态目录；诊断已接入备用目录"
        );
    }
    Some((
        Guard {
            workers,
            dropped,
            started,
        },
        subscription,
    ))
}

/// 窗口创建前的诊断接入句柄；即使窗口未绘制，析构也会启动并刷盘。
pub struct GuiGuard {
    ready: Arc<OnceLock<()>>,
    _guard: Guard,
}

impl GuiGuard {
    /// 放行后台写入线程；可重复调用，不等待目录定位、文件锁或写入。
    pub fn start(&self) {
        let _ = self.ready.set(());
    }
}

impl Drop for GuiGuard {
    fn drop(&mut self) {
        self.start();
    }
}

/// 仅接入内存队列和 panic hook。目录覆盖值或默认目录只在后台 writer 打开文件时使用。
pub fn init_gui(override_dir: Option<PathBuf>) -> Option<GuiGuard> {
    init_gui_with(
        override_dir,
        || std::env::var("JCH_LOG_LEVEL"),
        install_subscriber,
    )
    .map(|(guard, ())| guard)
}

pub(super) fn init_gui_with<S>(
    override_dir: Option<PathBuf>,
    configured_level: impl FnOnce() -> Result<String, std::env::VarError>,
    install: impl FnOnce(tracing::Dispatch) -> Option<S>,
) -> Option<(GuiGuard, S)> {
    let started = Instant::now();
    let configured = configured_level();
    let level = selected_level(configured.as_deref().ok());
    let ready = Arc::new(OnceLock::new());
    let directory = LazyLock::new(move || {
        override_dir.or_else(|| crate::app_paths::state_dir_unlogged().ok())
    });
    #[cfg(feature = "perf-tracing")]
    let directory = Arc::new(directory);
    let startup = GuiStartup::new(started, level);
    #[cfg(feature = "perf-tracing")]
    let perf_directory = Arc::clone(&directory);
    let (mut writer, worker) = NonBlockingBuilder::default()
        .buffered_lines_limit(GUI_QUEUE_LINES)
        .finish(DeferredWriter::new(&ready, move || {
            startup.open(directory.as_deref(), level)
        }));
    let workers = vec![worker];
    #[cfg(feature = "perf-tracing")]
    let mut workers = workers;
    #[cfg(feature = "perf-tracing")]
    let perf_writer = {
        let (writer, worker) = NonBlockingBuilder::default()
            .buffered_lines_limit(GUI_QUEUE_LINES)
            .finish(DeferredWriter::new(&ready, move || {
                perf_directory.as_deref().and_then(crate::perf::appender)
            }));
        workers.push(worker);
        Some(writer)
    };
    let dropped = writer.error_counter();
    #[cfg(not(feature = "perf-tracing"))]
    let perf_writer = None;
    let subscription = install(build_dispatch(
        BoundedRecords(writer.clone()),
        dropped.clone(),
        level,
        perf_writer,
    ))?;
    log_level_source(&configured, level);
    // 即使日志阈值抑制所有启动事件，也要唤醒诊断 writer 并尝试主目录/回退。
    let write_result = writer.write(&[]);
    debug_assert!(matches!(write_result, Ok(0)));
    Some((
        GuiGuard {
            ready,
            _guard: Guard {
                workers,
                dropped,
                started,
            },
        },
        subscription,
    ))
}

// fmt 对每个格式化事件调用一次 write_all；超限记录在进入有界队列之前摘要。
pub(super) struct BoundedRecords(pub(super) NonBlocking);

impl MakeWriter<'_> for BoundedRecords {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        Self(self.0.clone())
    }
}

impl io::Write for BoundedRecords {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() <= RECORD_LIMIT + 1 {
            return self.0.write(bytes);
        }
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            if line.len() > RECORD_LIMIT + 1 {
                self.0.write_all(summarize_record(line)?.as_bytes())?;
            } else {
                self.0.write_all(line)?;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub(super) struct GuiStartup {
    // 接入时捕获事件时间与线程；在知道实际文件路径后补齐该字段。
    pub(super) started_record: String,
}

impl GuiStartup {
    pub(super) fn new(started: Instant, level: LevelFilter) -> Self {
        let mut started_record = String::new();
        if level >= LevelFilter::INFO {
            let _ = header(
                &mut Writer::new(&mut started_record),
                tracing::Level::INFO,
                "logging",
                "application_started",
            );
            let _ = write!(
                started_record,
                " application=\"JchTools\" role=\"gui\" version=\"{}\" level=\"{level}\" mode=\"{}\" debug_assertions={} elapsed_ms={} message=\"应用诊断日志已启动\" log_directory=",
                env!("CARGO_PKG_VERSION"),
                build_mode(),
                cfg!(debug_assertions),
                elapsed_ms(started),
            );
        }
        Self { started_record }
    }

    pub(super) fn open(
        mut self,
        directory: Option<&Path>,
        level: LevelFilter,
    ) -> Option<ObservedWriter> {
        let (appender, removed, fallback_error) =
            open_diagnostics(directory, RetentionWait::Bounded, fallback_directory)?;
        if !self.started_record.is_empty() {
            let _ = quoted(
                &mut Writer::new(&mut self.started_record),
                &safe_error(&appender.directory.to_string_lossy()),
            );
            let _ = finish_record(&mut Writer::new(&mut self.started_record));
        }
        if let Some(error) = fallback_error.filter(|_| level >= LevelFilter::WARN) {
            let _ = header(
                &mut Writer::new(&mut self.started_record),
                tracing::Level::WARN,
                "logging",
                "diagnostic_directory_fallback",
            );
            let _ = write!(
                self.started_record,
                " stage=\"primary\" error_type=\"{:?}\"",
                error.kind()
            );
            if let Some(code) = error.raw_os_error() {
                let _ = write!(self.started_record, " error_code={code}");
            }
            self.started_record
                .push_str(" message=\"主日志目录暂不可用，已使用用户级备用目录\"");
            let _ = finish_record(&mut Writer::new(&mut self.started_record));
        }
        if removed > 0 && level >= LevelFilter::INFO {
            let _ = header(
                &mut Writer::new(&mut self.started_record),
                tracing::Level::INFO,
                "logging",
                "diagnostic_retention_completed",
            );
            let _ = write!(
                self.started_record,
                " removed_count={removed} failed_count=0 message=\"诊断日志保留期清理完成\"",
            );
            let _ = finish_record(&mut Writer::new(&mut self.started_record));
        }
        let mut writer = ObservedWriter::new(appender);
        let _ = writer.write_all(self.started_record.as_bytes());
        Some(writer)
    }
}

struct ProcessGuard {
    guard: Option<Guard>,
    flushing: bool,
}

static PROCESS_GUARD: Mutex<ProcessGuard> = Mutex::new(ProcessGuard {
    guard: None,
    flushing: false,
});
static PROCESS_FLUSHED: Condvar = Condvar::new();

pub fn hold_for_process(guard: Guard) {
    let mut slot = PROCESS_GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let old = slot.guard.replace(guard);
    drop(slot);
    drop(old);
}

/// 正常/强退统一刷盘，重复调用不会重复停止事件。
pub fn flush_before_exit() {
    let mut slot = PROCESS_GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // 并发退出不能看到空槽就 process::exit；等待期间不持有全局锁。
    while slot.flushing {
        slot = PROCESS_FLUSHED
            .wait(slot)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    let Some(guard) = slot.guard.take() else {
        return;
    };
    slot.flushing = true;
    drop(slot);
    drop(guard);
    PROCESS_GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .flushing = false;
    PROCESS_FLUSHED.notify_all();
}

pub struct FlushOnDrop;
impl Drop for FlushOnDrop {
    fn drop(&mut self) {
        flush_before_exit();
    }
}

fn detect_role() -> &'static str {
    static ROLE: LazyLock<&str> = LazyLock::new(|| {
        let executable = std::env::current_exe().ok();
        role_for_process(executable.as_deref(), std::env::args_os().nth(1).as_deref())
    });
    *ROLE
}

pub(super) fn service_name() -> &'static str {
    static NAME: LazyLock<String> = LazyLock::new(|| {
        std::env::current_exe()
            .ok()
            .as_deref()
            .and_then(Path::file_stem)
            .map_or_else(
                || "未知进程".to_owned(),
                |name| name.to_string_lossy().replace(['[', ']', '\r', '\n'], "_"),
            )
    });
    match detect_role() {
        "gui" => "主界面",
        "desktop-maintenance" => "工具箱安装维护",
        "codeagent-service" => "CodeAgent 服务",
        "xberg-broker" => "Xberg 代理",
        "background" => "工具箱后台",
        "background-temporary" => "工具箱临时后台",
        "background-maintenance" => "工具箱后台维护",
        "jchocr" => "jchocr",
        "meeting-booking-service" => "会议预约服务",
        "scheduled-tasks-service" => "定时任务服务",
        "system-pressure-service" => "系统压力服务",
        _ => &NAME,
    }
}

pub(super) fn role_for_process(
    executable: Option<&Path>,
    mode: Option<&std::ffi::OsStr>,
) -> &'static str {
    if executable
        .and_then(Path::file_name)
        .is_some_and(|name| {
            name.eq_ignore_ascii_case(crate::app_identity::BACKGROUND_EXE)
                || name.eq_ignore_ascii_case("jchtools-background.exe")
                || name.eq_ignore_ascii_case("jchtools-background")
        })
    {
        return match mode {
            Some(flag) if flag == "--service--xberg" => "background-temporary",
            Some(flag) if flag == "--maintenance-autostart" => "background-maintenance",
            Some(flag) if flag == "--xberg-broker" => "xberg-broker",
            _ => "background",
        };
    }
    let role = role_for_mode(mode);
    // jchocr 也会以内部代理模式重启自身；明确的代理角色优先于程序名。
    if role != "gui" {
        return role;
    }
    match executable.and_then(Path::file_stem) {
        Some(name) if name.eq_ignore_ascii_case("jchocr") => "jchocr",
        Some(name)
            if (name.eq_ignore_ascii_case("JchTools") || name.eq_ignore_ascii_case("JchTools-maintenance"))
                && matches!(mode.and_then(std::ffi::OsStr::to_str),
                    Some("--maintenance-stop" | "--installer-deploy" | "--installer-cli")) =>
        {
            "desktop-maintenance"
        }
        Some(name) if name.eq_ignore_ascii_case("JchTools") => "gui",
        _ => "unknown",
    }
}

pub(super) fn role_for_mode(mode: Option<&std::ffi::OsStr>) -> &'static str {
    match mode {
        Some(flag) if flag == "--meeting-booking-service" => "meeting-booking-service",
        Some(flag) if flag == "--scheduled-tasks-service" => "scheduled-tasks-service",
        Some(flag) if flag == "--system-pressure-service" => "system-pressure-service",
        Some(flag) if flag == std::ffi::OsStr::new("--codeagent-service") => "codeagent-service",
        Some(flag) if flag == std::ffi::OsStr::new("--xberg-broker") => "xberg-broker",
        _ => "gui",
    }
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        record_panic(info.payload(), info.location());
        default_hook(info);
    }));
}

pub(super) fn record_panic(
    payload: &dyn std::any::Any,
    location: Option<&std::panic::Location<'_>>,
) {
    let payload_kind = if payload.is::<&str>() || payload.is::<String>() {
        "string"
    } else {
        "opaque"
    };
    let location = location
        .map(|location| {
            let file = location.file().rsplit(['/', '\\']).next().unwrap_or("?");
            format!("{file}:{}:{}", location.line(), location.column())
        })
        .unwrap_or_default();
    tracing::error!(component = "logging", event = "application_panicked", payload_kind, %location, "进程 panic");
}
