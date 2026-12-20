//! 常开诊断日志（P-10）：与 perf 共用 tracing registry，不读取外部 RUST_LOG。
//!
//! 所有进程共用 `logs/` 下四级文件，各自最多 20 MiB，按整行保留最近 14 天。
//! 旧版日期和进程分段只按原保留期清理，不再续写。
//! 主目录不可写时使用当前用户 LocalAppData 下的 `JchTools/Logs`；测试构建只使用隔离状态目录
//! 下的 `logs-fallback`。两处失败仅向 stderr 报告错误类型/码，不影响业务。
//!
//! 每个事件为 UTC 微秒时间戳开头的单行，包含服务、级别、线程、组件、
//! 稳定 event 与当前 span 链。文本有界，控制字符转义，已知凭据与 URL 去敏；
//! 调用方仍不得提交文件/OCR/模型/终端/协议正文。panic 只记录元数据。
//! 日志阈值只过滤事件，INFO 关联 span 始终保留；启动模式描述实际 debug assertions
//! 配置（release 配置也可启用），不将其误当成 Cargo profile 或进程角色。
use std::fmt;
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{Instant, SystemTime};
pub const LOG_DIR: &str = "logs";
const LOG_FILES: [&str; 4] = ["debug.log", "info.log", "warn.log", "error.log"];
const RETENTION_DAYS: u64 = 14;
const TEXT_LIMIT: usize = 2048;
const FILE_LIMIT: u64 = 20 * 1024 * 1024;
const RECORD_LIMIT: usize = 65_536;

static OPERATION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn report_stderr(message: fmt::Arguments<'_>) {
    // stderr 可能已断开；诊断退化不能导致业务 panic 或析构二次 panic。
    let _ = writeln!(io::stderr().lock(), "{message}");
}

/// 进程级唯一 ID，不包含用户数据。
pub fn new_operation_id() -> String {
    let sequence = OPERATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("{}-{nanos}-{sequence}", std::process::id())
}

/// 本次进程运行共用的日志命名空间；只在首次使用时分配启动标识。
pub(crate) fn process_run_id() -> &'static str {
    static RUN_ID: LazyLock<String> = LazyLock::new(new_operation_id);
    &RUN_ID
}

// 独立随机种子区分同时启动的实例，避免把性能目录的 PID 带入行尾。
fn diagnostic_run_id() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static ID: LazyLock<u64> = LazyLock::new(|| RandomState::new().hash_one(process_run_id()));
    *ID
}

/// 建立独立操作 span；tracing 保留当前父 span，格式器输出完整上下文链。
#[must_use]
pub fn operation_span(component: &'static str, operation: &'static str) -> tracing::Span {
    operation_span_with_id(component, operation, &new_operation_id())
}

/// 建立复用已知请求 ID 的操作 span；异步调用方应使用 Instrument 传播。
pub fn operation_span_with_id(
    component: &'static str,
    operation: &'static str,
    operation_id: &str,
) -> tracing::Span {
    tracing::info_span!("operation", component, operation, operation_id)
}

#[must_use]
pub fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

mod appender;
mod environment;
mod format;
mod lifecycle;
mod sanitize;

pub use appender::Guard;
pub(crate) use environment::proxy_authority;
pub use environment::{child_environment, environment_var};
pub use lifecycle::{
    flush_before_exit, hold_for_process, init, init_for_process, init_gui, FlushOnDrop, GuiGuard,
};
pub use sanitize::{safe_endpoint, safe_error, safe_url};

#[cfg(test)]
pub(crate) fn with_isolated_default_log<T>(
    state_dir: &std::path::Path,
    run: impl FnOnce() -> T,
) -> Option<T> {
    let (appender, _, _) = appender::open_diagnostics(
        Some(state_dir), appender::RetentionWait::Blocking, |_| None,
    )?;
    let (writer, worker) = tracing_appender::non_blocking(appender::ObservedWriter::new(appender));
    let dropped = writer.error_counter();
    let dispatch = lifecycle::build_dispatch(
        lifecycle::BoundedRecords(writer), dropped, lifecycle::selected_level(None), None,
    );
    let result = tracing::dispatcher::with_default(&dispatch, run);
    drop(worker);
    Some(result)
}
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests;
