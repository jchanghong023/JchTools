//! P-16 / P-17：主窗口和托盘共用同一份安装缓存。只有持锁者能下载或交接安装。
mod notification;
mod transfer;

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

fn install_root(parent: &Path) -> &Path {
    // 安装器在旧文件被占用时会将整包移到安装根下的编号目录。
    let Some(name) = parent.file_name().and_then(|n| n.to_str()) else {
        return parent;
    };
    let suffix = name
        .strip_prefix("秒启工具箱-update-")
        .or_else(|| name.strip_prefix("JchTools-update-"));
    if suffix.is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
        && parent.join("update-installed").is_file()
    {
        return parent.parent().unwrap_or(parent);
    }
    parent
}

fn cache_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(io_error)?;
    let parent = exe.parent().ok_or("无法确定应用安装目录")?;
    let mut key = Sha256::new();
    key.update(install_root(parent).as_os_str().as_encoded_bytes());
    key.update(env!("JCHTOOLS_CNB_ROOT"));
    let state = jchtools_foundation::xberg_settings::state_dir()?;
    Ok(state.join("updates").join(hex::encode(key.finalize())))
}

pub fn directory() -> Result<PathBuf, String> {
    static PATH: LazyLock<Result<PathBuf, String>> = LazyLock::new(cache_path);
    let dir = PATH.as_ref().map_err(Clone::clone)?;
    let updates = dir.parent().ok_or("缺少更新缓存父目录")?;
    let state = updates.parent().ok_or("缺少用户状态目录")?;
    if !state.exists() {
        fs::create_dir_all(state).map_err(io_error)?;
    }
    for path in [state, updates, dir] {
        safe_dir(path)?;
    }
    Ok(dir.clone())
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

#[cfg(windows)]
fn installing(dir: &Path) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_TIMEOUT},
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };
    let Some(pid) = fs::read_to_string(dir.join("installer.pid"))
        .ok()
        .and_then(|s| s.parse().ok())
    else {
        return false;
    };
    // SAFETY: 仅查询先前启动的安装进程，不授予终止或写入权限。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: 句柄由上方成功打开，零超时不阻塞。
    let running = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
    // SAFETY: 本函数独占进程句柄，使用完后只关闭一次。
    unsafe {
        CloseHandle(handle);
    }
    running
}

#[cfg(not(windows))]
fn installing(_: &Path) -> bool {
    false
}

fn in_progress(dir: &Path) -> Status {
    match shared_status(dir) {
        active @ (Status::Downloading(..) | Status::Installing) => active,
        _ => Status::Checking,
    }
}

fn observe(dir: &Path) -> Result<Status, String> {
    use std::sync::Mutex;
    use std::time::SystemTime;
    // 观察者不占用下载锁，避免在 17:15 读状态恰好挡住当天唯一一次检查。
    // 只缓存页面显示，安装时始终重新校验。每次写入进度都会原子替换状态文件。
    static LAST: Mutex<Option<(PathBuf, SystemTime, Status)>> = Mutex::new(None);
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
        Status::Current => return Ok(state),
        _ => (),
    }
    if let Some((path, saved, result)) = LAST.lock().map_err(|_| "更新状态不可用")?.as_ref()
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
        *LAST.lock().map_err(|_| "更新状态不可用")? = Some((dir.to_owned(), time, result.clone()));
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
    let Some(_guard) = lock(dir)? else {
        return Ok(in_progress(dir));
    };
    if installing(dir) {
        return Ok(Status::Installing);
    }
    record(dir, &Status::Checking)?;
    tracing::info!(event = "app_update_check_started", "检查 CNB 正式版");
    let last = std::cell::Cell::new(None::<std::time::Instant>);
    let result = transfer::check(dir, cancel, |bytes, total| {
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
        if let Err(error) = notification::notify(dir, version) {
            tracing::warn!(event="update_notification_failed", %error, "可从关于页安装");
        }
    }
    Ok(state)
}

pub fn check() -> Status {
    directory()
        .and_then(|dir| run(&dir, &AtomicBool::new(false)))
        .unwrap_or_else(Status::Failed)
}

pub fn automatic(cancel: &AtomicBool) {
    if let Err(error) = directory().and_then(|dir| run(&dir, cancel)) {
        tracing::warn!(event="app_update_unavailable", %error);
    }
}

pub fn install(version: &str, prepare: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    handoff(&directory()?, version, prepare)
}

fn handoff(
    dir: &Path,
    version: &str,
    prepare: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    #[cfg(windows)]
    let _pins = dir
        .ancestors()
        .take(3)
        .map(pin)
        .collect::<Result<Vec<_>, _>>()?;
    let _guard = lock(dir)?.ok_or("更新操作进行中，请稍后重试")?;
    if installing(dir) {
        return Err("安装程序已启动".into());
    }
    let (path, _verified_file) = transfer::verified(dir, version)?;
    record(dir, &Status::Installing)?;
    let launch = prepare().and_then(|()| {
        std::process::Command::new(path)
            .arg("/JchUpdate")
            .spawn()
            .map_err(|e| format!("无法启动安装程序：{e}"))
    });
    match launch {
        Ok(child) => {
            tracing::info!(
                event = "update_installer_started",
                version,
                pid = child.id()
            );
            if let Err(error) = store(dir, "installer.pid", child.id().to_string().as_bytes()) {
                tracing::error!(event="installer_state_failed", %error);
            }
            Ok(())
        }
        Err(error) => {
            record(dir, &Status::Ready(version.to_owned()))?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests;
