//! P-16 / P-17：主窗口和托盘共用同一份安装缓存。只有持锁者能下载或启动安装器。
mod installation;
mod notification;
mod transfer;
pub use installation::{install, install_detached};

use jchtools_foundation::app_paths::{install_root, state_dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    LazyLock,
};
use uuid::Uuid;

/// 用户点击安装后由安装入口放置；运行中的检查在下一安全点让位并释放更新锁。
pub(super) const INSTALL_WAIT: &str = "install.wait";
pub(super) const INSTALL_YIELD: &str = "更新检查已让位给用户安装";

pub use notification::{accept_activation, activation, mark_prompt_shown, prompt_shown, verify_activation};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Idle,
    Checking,
    Downloading(u64, u64),
    Ready(String),
    Failed(String),
    Current,
    Installing,
}

fn io_error(error: impl std::fmt::Display) -> String {
    format!("无法访问更新缓存：{error}")
}

fn safe_dir(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(io_error(e)),
            }
            fs::symlink_metadata(path).map_err(io_error)?
        }
        Err(e) => return Err(io_error(e)),
    };
    if !meta.is_dir() || is_link(&meta) {
        return Err("更新缓存目录不安全".into());
    }
    Ok(())
}

#[cfg(windows)]
fn is_link(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
}

#[cfg(not(windows))]
fn is_link(meta: &fs::Metadata) -> bool {
    meta.is_symlink()
}



fn cache_key(parent: &Path, channel: &str) -> String {
    let mut key = Sha256::new();
    key.update(install_root(parent).as_os_str().as_encoded_bytes());
    key.update(channel);
    hex::encode(key.finalize())
}

fn cache_path(
    executable: impl FnOnce() -> io::Result<PathBuf>,
    state: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    let exe = executable().map_err(io_error)?;
    let parent = exe.parent()
        .filter(|_| exe.is_absolute())
        .ok_or("无法确定应用安装目录")?;
    let state = state()?;
    Ok(state.join("updates").join(cache_key(parent, env!("JCHTOOLS_CNB_ROOT"))))
}

/// 在给定缓存路径下确保状态/更新/缓存三级目录安全存在（离线测试直接驱动）。
fn directory_at(dir: &Path) -> Result<PathBuf, String> {
    let updates = dir.parent().ok_or("缺少更新缓存父目录")?;
    let state = updates.parent().ok_or("缺少用户状态目录")?;
    if !state.exists() {
        fs::create_dir_all(state).map_err(io_error)?;
    }
    for path in [state, updates, dir] {
        safe_dir(path)?;
    }
    Ok(dir.to_owned())
}

pub fn directory() -> Result<PathBuf, String> {
    static PATH: LazyLock<Result<PathBuf, String>> = LazyLock::new(|| {
        cache_path(
            std::env::current_exe,
            state_dir,
        )
    });
    directory_at(PATH.as_ref().map_err(Clone::clone)?)
}

// Windows 不共享删除权限，避免校验文件后到启动安装器之间替换目录。
#[cfg(windows)]
fn pin(path: &Path) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_dir() || is_link(&meta) {
        return Err("更新目录已被替换".into());
    }
    Ok(file)
}

fn lock(dir: &Path) -> Result<Option<File>, String> {
    let mut options = OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    let file = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("update.lock"))
        .map_err(io_error)?;
    if is_link(&file.metadata().map_err(io_error)?) {
        return Err("更新锁路径不安全".into());
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(io_error(e)),
    }
}

fn store(dir: &Path, name: &str, data: &[u8]) -> Result<(), String> {
    let tmp = dir.join(Uuid::new_v4().simple().to_string());
    let mut file = File::create_new(&tmp).map_err(io_error)?;
    let result = file.write_all(data);
    drop(file);
    if let Err(error) = result.and_then(|()| fs::rename(&tmp, dir.join(name))) {
        let _ = fs::remove_file(tmp);
        return Err(io_error(error));
    }
    Ok(())
}

fn record(dir: &Path, status: &Status) -> Result<(), String> {
    let json = serde_json::to_vec(status).map_err(|e| e.to_string())?;
    store(dir, "progress.json", &json)
}

fn shared_status(dir: &Path) -> Status {
    fs::read(dir.join("progress.json"))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

fn installing(dir: &Path) -> bool {
    installation::unresolved(dir)
}

fn in_progress(dir: &Path) -> Status {
    match shared_status(dir) {
        active @ (Status::Downloading(..) | Status::Installing) => active,
        _ => Status::Checking,
    }
}

type DisplayCache = std::sync::Mutex<Option<(PathBuf, std::time::SystemTime, Status)>>;

fn observe(dir: &Path) -> Result<Status, String> {
    static LAST: DisplayCache = DisplayCache::new(None);
    observe_with(dir, &LAST, installing)
}

fn observe_with(
    dir: &Path,
    cache: &DisplayCache,
    installing: impl FnOnce(&Path) -> bool,
) -> Result<Status, String> {
    // 只缓存页面显示，安装时始终重新校验。每次写入进度都会原子替换状态文件。
    let state = shared_status(dir);
    match state {
        Status::Installing => {
            // 结算和下一次启动使用同一把锁，不能误清理另一进程刚记录的新尝试。
            let Some(_guard) = lock(dir)? else { return Ok(state) };
            if installing(dir) {
                return Ok(state);
            }
        }
        Status::Checking | Status::Downloading(..) if lock(dir)?.is_none() => return Ok(state),
        // 就绪状态写入后，等待更新锁释放再展示安装按钮。
        Status::Ready(_) if lock(dir)?.is_none() => return Ok(Status::Checking),
        Status::Current => return Ok(state),
        _ => (),
    }
    let stamp = fs::metadata(dir.join("progress.json"))
        .and_then(|m| m.modified())
        .ok();
    if let Some((path, saved, result)) = cache.lock().map_err(|_| "更新状态不可用")?.as_ref()
    {
        if path == dir && Some(*saved) == stamp {
            return Ok(result.clone());
        }
    }
    let result = transfer::ready(dir)?.map_or_else(
        || match state {
            Status::Failed(_) => state,
            _ => Status::Idle,
        },
        Status::Ready,
    );
    if let Some(time) = stamp {
        *cache.lock().map_err(|_| "更新状态不可用")? = Some((dir.to_owned(), time, result.clone()));

    }
    Ok(result)
}

/// 仅在后台线程调用。跨进程恢复就绪包时需要读取文件并重新验摘要。
pub fn status() -> Status {
    directory()
        .and_then(|dir| observe(&dir))
        .unwrap_or_else(Status::Failed)
}

fn run(dir: &Path, cancel: &AtomicBool) -> Result<Status, String> {
    run_with(
        dir,
        cancel,
        installing,
        |progress| transfer::check(dir, cancel, progress),
    )
}

fn run_with(
    dir: &Path,
    cancel: &AtomicBool,
    installing: impl FnOnce(&Path) -> bool,
    check: impl FnOnce(&dyn Fn(u64, u64)) -> Result<Option<String>, String>,
) -> Result<Status, String> {
    let Some(_guard) = lock(dir)? else {
        return Ok(in_progress(dir));
    };
    if installing(dir) {
        return Ok(Status::Installing);
    }
    transfer::reclaim(dir);
    record(dir, &Status::Checking)?;
    tracing::info!(event = "app_update_check_started", "检查 CNB 正式版");
    let last = std::cell::Cell::new(None::<std::time::Instant>);
    let result = check(&|bytes, total| {
        if last.get().is_none_or(|at| at.elapsed().as_millis() >= 250) || bytes == total {
            last.set(Some(std::time::Instant::now()));
            if let Err(error) = record(dir, &Status::Downloading(bytes, total)) {
                tracing::warn!(event="update_progress_failed", %error);
            }
        }
    });
    let state = match result {
        _ if cancel.load(Ordering::Acquire) => Status::Idle,
        Ok(Some(version)) => Status::Ready(version),
        Ok(None) => Status::Current,
        Err(error) if error == INSTALL_YIELD => Status::Idle,
        Err(error) => Status::Failed(error),
    };
    record(dir, &state)?;
    tracing::info!(event="app_update_check_finished", result=?state);
    Ok(state)
}

pub fn check() -> Status {
    manual_check(directory(), run)
}

fn manual_check(
    cache: Result<PathBuf, String>,
    run: impl FnOnce(&Path, &AtomicBool) -> Result<Status, String>,
) -> Status {
    cache
        .inspect_err(|error| log_update_failure("manual_check", "cache_directory", error))
        .and_then(|dir| {
            run(&dir, &AtomicBool::new(false)).inspect_err(|error| {
                log_update_failure("manual_check", "check_or_save_status", error)
            })
        })
        .unwrap_or_else(Status::Failed)
}

fn log_update_failure(operation: &'static str, stage: &'static str, error: &str) {
    tracing::error!(event = "app_update_failed", operation, stage, reason = %jchtools_foundation::logging::safe_error(error), "应用更新操作未完成");
}

/// 仅返回已释放更新锁的就绪版本。是否展示窗口由常驻后台决定。
pub fn automatic(cancel: &AtomicBool) -> Option<String> {
    use jchtools_foundation::{background_runtime::publish, tool_catalog::CapabilityKey};
    automatic_with(
        cancel,
        || directory().and_then(|dir| run(&dir, cancel)),
        |state, reason| publish(CapabilityKey::Updates, state, reason),
    )
}

fn automatic_with(
    cancel: &AtomicBool,
    check: impl FnOnce() -> Result<Status, String>,
    mut publish: impl FnMut(jchtools_foundation::background_runtime::Status, Option<&'static str>),
) -> Option<String> {
    use jchtools_foundation::background_runtime::Status as RuntimeStatus;
    publish(RuntimeStatus::Working, None);
    let result = check();
    let (state, reason, version) = match result {
        Err(error) | Ok(Status::Failed(error)) => {
            tracing::warn!(event="app_update_unavailable", %error);
            (RuntimeStatus::Failed, Some("无法完成自动更新检查"), None)
        }
        Ok(_) if cancel.load(Ordering::Acquire) => (RuntimeStatus::Stopping, None, None),
        Ok(Status::Ready(version)) => (RuntimeStatus::Ready, None, Some(version)),
        Ok(_) => (RuntimeStatus::Ready, None, None),
    };
    publish(state, reason);
    version
}

#[cfg(test)]
mod tests;
