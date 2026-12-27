use anyhow::Result;

pub(super) fn observe_archive<T>(
    operation: &'static str,
    control: &jchtools_file_core::control::Control,
    run: impl FnOnce(&mut &'static str) -> Result<T>,
) -> Result<T> {
    let span = jchtools_foundation::logging::operation_span("archive", operation);
    let _entered = span.enter();
    let started = std::time::Instant::now();
    let mut stage = "archive_boundary";
    tracing::debug!(
        event = "archive_operation_started",
        operation,
        "归档操作开始"
    );
    let result = run(&mut stage);
    let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
    match &result {
        Ok(_) => tracing::debug!(
            event = "archive_operation_completed",
            operation,
            stage,
            elapsed_ms,
            "归档操作完成"
        ),
        Err(_) if control.is_cancelled() => tracing::info!(
            event = "archive_operation_cancelled",
            operation,
            stage,
            elapsed_ms,
            "归档操作已取消"
        ),
        Err(error) => {
            let io = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<std::io::Error>());
            tracing::error!(
                event = "archive_operation_failed",
                operation,
                stage,
                elapsed_ms,
                error_type = if io.is_some() {
                    "io"
                } else if stops_extraction(error) {
                    "extraction_stop"
                } else {
                    "archive_boundary"
                },
                error_code = io.and_then(std::io::Error::raw_os_error),
                "归档操作失败"
            );
        }
    }
    result
}
pub(super) fn member_rejected(code: &'static str, member: &str) {
    tracing::error!(event = "archive_member_rejected", stage = "member_validation",
        error_type = "archive_validation", error_code = code,
        member = %jchtools_foundation::logging::safe_error(member), "归档成员安全校验拒绝");
}

/// 任务级中止信号（X-05/X-06/X-08）：空间不足、发布中断或源包清理失败都不是包损坏。
/// 保留已落盘结果与尚未删除的源项，停止整个任务，不隔离本包。
#[derive(Debug)]
pub(super) struct StopExtraction(pub(super) String);

impl std::fmt::Display for StopExtraction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StopExtraction {}

#[derive(Debug)]
pub(super) struct SourceCleanupFailure(pub(super) String);

impl std::fmt::Display for SourceCleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SourceCleanupFailure {}

/// 任务级中止也可作为 anyhow 上下文，以保留底层 I/O 错误及原生错误码。
fn disk_full(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::StorageFull
        || matches!(error.raw_os_error(), Some(112 | 39))
}

pub(super) fn stops_extraction(error: &anyhow::Error) -> bool {
    error.is::<StopExtraction>()
        || error.is::<SourceCleanupFailure>()
        || error.chain().any(|cause| {
            cause.downcast_ref::<StopExtraction>().is_some()
                || cause.downcast_ref::<std::io::Error>().is_some_and(disk_full)
        })
}
