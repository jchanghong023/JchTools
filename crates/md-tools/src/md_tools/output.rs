//! 输出临时文件、分片命名与目标占用检查（F05/M-07/M-11）。
use anyhow::{Context as _, Result};
use std::{
    fs::{File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

/// 在输出目录内创建本次任务独有的临时文件（F05/M-07/M-11：合并与拆分都先写
/// 临时文件再改名落盘，失败或取消时不留半成品输出；拆分的确认覆盖经 rename
/// 替换目录项，与已存在目标同 inode 的硬链接（如输入的另一名字）不会被截断，
/// M-08 原文件不修改由此保证）。名称带进程号、纳秒时戳与递增序号且不以 `.md`
/// 结尾，不会被下一次扫描当作输入；`create_new` 保证绝不覆盖任何已有文件。
pub(super) fn create_md_temp_output(dir: &Path) -> Result<(PathBuf, File)> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let mut attempt = 0u32;
    loop {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(
            ".jchtools-md-out-{}-{nanos}-{sequence}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists && attempt < 8 => {
                attempt += 1;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("创建输出临时文件失败：{}", candidate.display()));
            }
        }
    }
}

/// 只有预检时已获确认的目标可以替换。其余交给文件系统原子判定，避免检查与改名之间被抢占。
pub(super) fn publish_md_output(source: &Path, target: &Path, replace: bool) -> Result<()> {
    tracing::debug!(event = "md_output_commit_started", source = %source.display(), target = %target.display(), replace, "开始发布 MD 输出");
    let result = if replace {
        std::fs::rename(source, target).map_err(anyhow::Error::from)
    } else {
        jchtools_file_core::fsutil::rename_noreplace(source, target)
    };
    match &result {
        Ok(()) => {
            tracing::debug!(event = "md_output_commit_completed", source = %source.display(), target = %target.display(), replace, "MD 输出已发布")
        }
        Err(error) => {
            let io = error.downcast_ref::<std::io::Error>();
            tracing::error!(event = "md_output_commit_failed", source = %source.display(), target = %target.display(), replace, error_type = ?io.map(std::io::Error::kind), error_code = io.and_then(std::io::Error::raw_os_error), "MD 输出发布失败");
        }
    }
    result
}

/// 只删除本任务创建的临时文件；清理失败时把实际保留位置附在原失败上。
pub(super) fn discard_md_temp(path: &Path, cause: anyhow::Error) -> anyhow::Error {
    match std::fs::remove_file(path) {
        Ok(()) => cause,
        Err(error) if error.kind() == ErrorKind::NotFound => cause,
        Err(error) => {
            tracing::warn!(
                event = "md_cleanup_failed",
                stage = "temporary_output_cleanup",
                path = %path.display(),
                error_type = ?error.kind(),
                error_code = error.raw_os_error(),
                "MD 临时文件清理失败"
            );
            cause.context(format!("临时文件未清理，请检查 {}（{error}）", path.display()))
        }
    }
}

/// 拆分输出文件名（M-11）：`document.md` → `document_001.md`、`document_002.md`…
/// 至少三位编号；分片总数超过 999 时统一扩大编号宽度（按总数确定），
/// 保证文件名排序与编号数值顺序一致、互不重名。
pub fn split_names(file_name: &str, count: usize) -> Vec<String> {
    let stem = file_name.rsplit_once('.').map_or(file_name, |(s, _)| s);
    let width = count.to_string().len().max(3);
    (1..=count)
        .map(|i| format!("{stem}_{i:0width$}.md"))
        .collect()
}

/// 输出路径已有目录项即视为冲突，包含目标不存在或无法解析的 reparse point。
/// 不跟随链接，保证合并、拆分与界面确认采用同一占用判定（M-07/M-11）。
pub fn output_entry_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// 目标目录中已存在的同名分片（M-11：写入前检测，不静默覆盖）。
pub(super) fn conflicting_outputs(
    out_dir: &Path,
    names: &[String],
    control: &jchtools_file_core::control::Control,
) -> Result<Vec<PathBuf>> {
    let mut conflicts = Vec::new();
    for name in names {
        control.checkpoint()?;
        let path = out_dir.join(name);
        if output_entry_exists(&path) {
            conflicts.push(path);
        }
    }
    control.checkpoint()?;
    Ok(conflicts)
}
