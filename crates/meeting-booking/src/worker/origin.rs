//! 仅当前登记的安装可按安装器保留的原入口记录接回旧目录的预约。
use crate::Result;
use std::{
    fs,
    io::{self, Read},
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

const INVALID: &str = "无法核实预约原安装入口";

fn plain(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & 0x400 == 0 // FILE_ATTRIBUTE_REPARSE_POINT
}

// 安装器允许清理原目录。缺失的路径分量只能按记录原样比对，不猜测替代位置。
fn directory(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || path.parent().is_none()
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err(INVALID.into());
    }
    let mut existing = None;
    for part in path.ancestors() {
        match fs::symlink_metadata(part) {
            Ok(meta) if meta.is_dir() && plain(&meta) => {
                existing.get_or_insert(part);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && existing.is_none() => {}
            _ => return Err(INVALID.into()),
        }
    }
    let base = existing.ok_or(INVALID)?;
    let mut normalized = base.canonicalize().map_err(|_| INVALID)?;
    if base != path {
        normalized.push(path.strip_prefix(base).map_err(|_| INVALID)?);
    }
    Ok(normalized)
}

fn numbered(path: &Path, root: &Path) -> bool {
    path.parent() == Some(root)
        && path.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
            name.strip_prefix("秒启工具箱-update-")
                .or_else(|| name.strip_prefix("JchTools-update-"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn previous(running: &Path) -> Result<PathBuf> {
    let marker = running.join(".jchtools-entry-source");
    let meta = fs::symlink_metadata(&marker).map_err(|_| INVALID)?;
    if !plain(&meta) || !meta.is_file() || meta.len() > 32_768 {
        return Err(INVALID.into());
    }
    let mut record = String::new();
    fs::File::open(marker)
        .and_then(|f| f.take(32_769).read_to_string(&mut record))
        .map_err(|_| INVALID)?;
    if record.len() > 32_768 || record.contains(['\0', '\r', '\n']) {
        return Err(INVALID.into());
    }
    let mut fields = record.split('|');
    let root = directory(Path::new(fields.next().ok_or(INVALID)?))?;
    let prior = directory(Path::new(fields.next().ok_or(INVALID)?))?;
    let uninstall = fields.next().ok_or(INVALID)?;
    if fields.next().is_some() || prior == running || (prior != root && !numbered(&prior, &root)) {
        return Err(INVALID.into());
    }
    if !uninstall.is_empty() {
        let exe = Path::new(uninstall);
        let name = exe.file_name().and_then(|n| n.to_str()).ok_or(INVALID)?.to_ascii_lowercase();
        if !name.starts_with("unins") || !name.ends_with(".exe")
            || directory(exe.parent().ok_or(INVALID)?)? != root
        {
            return Err(INVALID.into());
        }
    }
    Ok(prior)
}

pub(super) fn matches(running: &Path, owner: &Path, registered: Option<&Path>) -> Result<bool> {
    let Some(registered) = registered else { return Ok(false) };
    if directory(registered)? != running {
        return Ok(false);
    }
    tracing::debug!(event = "meeting_origin_read", path = %running.display(), "核实预约原安装入口");
    let result = previous(running).and_then(|prior| Ok(prior == directory(owner)?));
    match &result {
        Ok(matched) => tracing::info!(event = "meeting_origin_checked", matched, "已核对预约原安装入口"),
        Err(reason) => tracing::warn!(event = "meeting_origin_invalid", reason, "保留原预约记录"),
    }
    result
}
