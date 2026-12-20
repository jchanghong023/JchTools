//! P-16 / P-17：主窗口和托盘共用同一份安装缓存。只有持锁者能下载或交接安装。
mod installation;
mod notification;
mod transfer;
pub use installation::install;
#[cfg(windows)]
pub use installation::AcceptedUpdate;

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

pub use notification::{accept_activation, activation, verify_activation};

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

/// 安装器退出不等于成功。只消费本轮已校验安装器留下的固定枚举回执。
fn observe_install_receipt(dir: &Path) {
    let marker = dir.join("installer.attempt");
    let Ok(attempt) = fs::read_to_string(&marker) else {
        return;
    };
    let Ok(id) = Uuid::parse_str(attempt.trim()) else {
        return;
    };
    let operation_id = id.simple().to_string();
    let Some(result) = terminal_receipt(dir, &operation_id, "result") else { return; };
    // Retain the terminal result. Multiple observers cannot consume a matching receipt twice.
    let receipt = dir.join(format!("installer-{operation_id}.result"));
    if fs::rename(receipt, dir.join(format!("installer-{operation_id}.outcome"))).is_ok() {
        if result == "completed" {
            tracing::info!(event = "update_installer_outcome", %operation_id, result, "安装器确认升级完成");
        } else {
            tracing::warn!(event = "update_installer_outcome", %operation_id, result, "安装器未确认完成升级");
        }
    }
}

fn terminal_receipt(dir: &Path, id: &str, suffix: &str) -> Option<&'static str> {
    let receipt = dir.join(format!("installer-{id}.{suffix}"));
    let bytes = match File::open(&receipt) {
        Ok(file) => {
            use io::Read as _;
            let mut bytes = Vec::new();
            file.take(65).read_to_end(&mut bytes).ok()?;
            bytes
        }
        Err(_) => return None,
    };
    Some(match bytes.as_slice() {
        b"completed" => "completed",
        b"not_started" => "not_started",
        b"policy_rejected" => "policy_rejected",
        b"install_root_mismatch" => "install_root_mismatch",
        b"install_directory_denied" => "install_directory_denied",
        b"maintenance_failed" => "maintenance_failed",
        b"cli_preparation_failed" => "cli_preparation_failed",
        b"program_directory_failed" => "program_directory_failed",
        b"prepared_but_incomplete" => "prepared_but_incomplete",
        b"install_incomplete" => "install_incomplete",
        b"postinstall_incomplete" => "postinstall_incomplete",
        _ => return None, // 安装器可能仍在写入，下一次状态读取继续观察。
    })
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
    // 观察者不占用下载锁，避免在 17:15 读状态恰好挡住当天唯一一次检查。
    // 只缓存页面显示，安装时始终重新校验。每次写入进度都会原子替换状态文件。
    observe_install_receipt(dir);
    let stamp = fs::metadata(dir.join("progress.json"))
        .and_then(|m| m.modified())
        .ok();
    let state = shared_status(dir);
    match state {
        Status::Checking | Status::Downloading(..) | Status::Installing => {
            if lock(dir)?.is_none() || installing(dir) {
                return Ok(state);
            }
        }
        // 安装包已落盘，但生成系统通知仍持有更新锁，不能提前展示可点击的安装按钮。
        Status::Ready(_) if lock(dir)?.is_none() => return Ok(Status::Checking),
        Status::Current => return Ok(state),
        _ => (),
    }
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
        notification::notify,
    )
}

fn run_with(
    dir: &Path,
    cancel: &AtomicBool,
    installing: impl FnOnce(&Path) -> bool,
    check: impl FnOnce(&dyn Fn(u64, u64)) -> Result<Option<String>, String>,
    notify: impl FnOnce(&Path, &str) -> Result<(), String>,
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
        Err(error) => Status::Failed(error),
    };
    record(dir, &state)?;
    tracing::info!(event="app_update_check_finished", result=?state);
    if let Status::Ready(version) = &state {
        if let Err(error) = notify(dir, version) {
            tracing::warn!(event="update_notification_failed", %error, "可从关于页安装");
        }
    }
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

pub fn automatic(cancel: &AtomicBool) {
    use jchtools_foundation::{background_runtime::{publish, Status as RuntimeStatus}, tool_catalog::CapabilityKey};
    publish(CapabilityKey::Updates, RuntimeStatus::Working, None);
    let (state, reason) = match directory().and_then(|dir| run(&dir, cancel)) {
        Err(error) => {
            tracing::warn!(event="app_update_unavailable", %error);
            (RuntimeStatus::Failed, Some("无法完成自动更新检查"))
        }
        Ok(Status::Failed(_)) => (RuntimeStatus::Failed, Some("无法完成自动更新检查")),
        Ok(_) if cancel.load(Ordering::Acquire) => (RuntimeStatus::Stopping, None),
        Ok(_) => (RuntimeStatus::Ready, None),
    };
    publish(CapabilityKey::Updates, state, reason);
}

#[cfg(test)]
mod tests;
