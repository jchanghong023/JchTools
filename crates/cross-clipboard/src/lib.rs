//! CC-01～CC-04：共用接收、转换及 Git 传输，不依赖界面。
//! 草稿由 GUI 持有，接收状态和正文只保存在后台内存。
mod convert;
#[cfg(windows)]
mod receiver;
#[cfg(test)]
mod tests;
mod transport;

pub use convert::{clipboard_png, render};
#[cfg(windows)]
pub use receiver::{ReceiveLog, ReceiveStatus, Receiver};
pub use transport::{check, send, SEND_UNCONFIRMED};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Read,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

pub const LIMIT: usize = 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub repository: String,
    pub paused: bool,
    // 暂停后立即恢复也必须废弃暂停前的任务。
    #[serde(default)]
    pub revision: u64,
    // 不保存曾使用过的仓库地址，只按其摘要区分接收进度。
    pub received: BTreeMap<String, String>,
    // 剪贴板写入前登记；若写入中断，重启后不自动重放。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending: BTreeMap<String, String>,
}

/// 仅在首帧后的用户入口或显式接收操作中解析持久配置与已收确认。
pub fn settings_path(root: &Path) -> Result<std::path::PathBuf, String> {
    use jchtools_foundation::app_paths::{group_dir, Group};
    Ok(group_dir(root, Group::CrossClipboard)?.join("cross-clipboard.json"))
}

impl Settings {
    pub fn key(&self) -> String {
        blake3::hash(self.repository.as_bytes())
            .to_hex()
            .to_string()
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        Self::read_configuration(path, |e| Err(format!("剪贴板配置无效：{e}")))
    }

    fn read_configuration(
        path: &Path,
        invalid: impl FnOnce(serde_json::Error) -> Result<Self, String>,
    ) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).or_else(invalid),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("无法读取剪贴板配置：{e}")),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file_mut(), self)?;
        file.persist(path)?;
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Text(String),
    Image(Vec<u8>),
    File(String, Vec<u8>),
}

struct Delivery {
    oid: String,
    cancel: Arc<AtomicBool>,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Item {
    pub fn len(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::Image(b) | Self::File(_, b) => b.len(),
        }
    }

    pub fn valid_name(name: &str) -> bool {
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        !name.is_empty()
            && name.len() <= 1024
            && !name.ends_with([' ', '.'])
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(char::is_control)
            && !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !["COM", "LPT"].iter().any(|p| {
                stem.strip_prefix(p)
                    .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s))
            })
    }

    pub fn file(path: &Path, remaining: usize) -> Result<Self, String> {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("文件名无效")?;
        if !Self::valid_name(name) {
            return Err(format!("{name}：文件名无效"));
        }
        let failed = |_| format!("{name}：无法读取文件");
        let meta = path.symlink_metadata().map_err(failed)?;
        if !meta.is_file() {
            return Err(format!("{name}：请选普通文件"));
        }
        let oversized = || format!("{name}：原件合计超过 1 MB，请缩减后再添加");
        if meta.len() > remaining as u64 {
            return Err(oversized());
        }
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).map_err(|_| oversized())?);
        File::open(path)
            .map_err(failed)?
            .take(remaining as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(failed)?;
        if bytes.len() > remaining {
            return Err(oversized());
        }
        Ok(Self::File(name.to_owned(), bytes))
    }
}

#[must_use]
enum ClipboardAttempt {
    Written,
    CancelledBeforeWrite,
    Failed(&'static str, arboard::Error),
}

#[cfg(not(test))]
fn clipboard_attempt(text: &str, cancel: &AtomicBool) -> ClipboardAttempt {
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(error) => return ClipboardAttempt::Failed("open_clipboard", error),
    };
    if cancel.load(Ordering::Acquire) {
        return ClipboardAttempt::CancelledBeforeWrite;
    }
    match clipboard.set_text(text) {
        Ok(()) => ClipboardAttempt::Written,
        Err(error) => ClipboardAttempt::Failed("write_clipboard", error),
    }
}

#[cfg(test)]
enum ClipboardScript {
    Written,
    OpenFailed(arboard::Error),
    BeforeWriteCancelled,
    WriteFailed(arboard::Error, bool),
    Callback(Box<dyn FnOnce() -> ClipboardAttempt>),
}

#[cfg(test)]
thread_local! {
    static CLIPBOARD_SCRIPT: std::cell::RefCell<std::collections::VecDeque<ClipboardScript>> =
        std::cell::RefCell::new(std::collections::VecDeque::new());
    static CLIPBOARD_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CLIPBOARD_LAST_TEXT: std::cell::RefCell<String> =
        const { std::cell::RefCell::new(String::new()) };
}

#[cfg(test)]
fn clipboard_attempt(text: &str, cancel: &AtomicBool) -> ClipboardAttempt {
    CLIPBOARD_CALLS.with(|calls| calls.set(calls.get() + 1));
    CLIPBOARD_LAST_TEXT.with(|last| *last.borrow_mut() = text.to_owned());
    match CLIPBOARD_SCRIPT.with(|script| script.borrow_mut().pop_front()) {
        // 未脚本化的调用（测试派生线程）按成功处理；脚本用例另行断言调用次数。
        None | Some(ClipboardScript::Written) => ClipboardAttempt::Written,
        Some(ClipboardScript::OpenFailed(error)) => {
            ClipboardAttempt::Failed("open_clipboard", error)
        }
        Some(ClipboardScript::Callback(callback)) => callback(),
        Some(ClipboardScript::BeforeWriteCancelled) => {
            cancel.store(true, Ordering::Release);
            ClipboardAttempt::CancelledBeforeWrite
        }
        Some(ClipboardScript::WriteFailed(error, set_cancel)) => {
            if set_cancel {
                cancel.store(true, Ordering::Release);
            }
            ClipboardAttempt::Failed("write_clipboard", error)
        }
    }
}

#[cfg(test)]
fn script_clipboard(outcomes: Vec<ClipboardScript>) {
    CLIPBOARD_SCRIPT.with(|script| *script.borrow_mut() = outcomes.into());
    CLIPBOARD_CALLS.with(|calls| calls.set(0));
    CLIPBOARD_LAST_TEXT.with(|last| last.borrow_mut().clear());
}

#[cfg(test)]
fn clipboard_calls() -> usize {
    CLIPBOARD_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn clipboard_last_text() -> String {
    CLIPBOARD_LAST_TEXT.with(|last| last.borrow().clone())
}

pub fn write_clipboard(text: &str, cancel: &AtomicBool, closed: &Mutex<bool>) -> Result<(), String> {
    write_clipboard_with_commit(text, cancel, closed, || {})
}

fn write_clipboard_with_commit(
    text: &str,
    cancel: &AtomicBool,
    closed: &Mutex<bool>,
    confirm: impl FnOnce(),
) -> Result<(), String> {
    if text.is_empty() || text.contains('\0') {
        return Err("没有可写入的文字或包含空字符，原剪贴板未改动".into());
    }
    let span = jchtools_foundation::logging::operation_span("cross_clipboard", "publish_clipboard");
    let _entered = span.enter();
    let request_id = jchtools_foundation::logging::new_operation_id();
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        let closed = closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *closed || cancel.load(Ordering::Acquire) {
            return Err("已取消接收".into());
        }
        let _attempt =
            tracing::info_span!("clipboard_publish", %request_id, attempt = attempt + 1).entered();
        tracing::debug!(
            event = "cross_clipboard_publish_started",
            bytes = text.len(),
            "尝试写入系统剪贴板"
        );
        let (stage, error) = match clipboard_attempt(text, cancel) {
            ClipboardAttempt::CancelledBeforeWrite => {
                tracing::info!(
                    event = "cross_clipboard_publish_cancelled",
                    stage = "before_write",
                    "写入系统剪贴板前已取消"
                );
                continue;
            }
            ClipboardAttempt::Written => {
                confirm();
                tracing::info!(
                    event = "cross_clipboard_publish_completed",
                    "已写入系统剪贴板"
                );
                return Ok(());
            }
            ClipboardAttempt::Failed(stage, error) => (stage, error),
        };
        // Unknown 可能携带平台错误正文；只记录 arboard 的稳定分类。
        let category = match error {
            arboard::Error::ContentNotAvailable => "content_unavailable",
            arboard::Error::ClipboardNotSupported => "unsupported",
            arboard::Error::ClipboardOccupied => "occupied",
            arboard::Error::ConversionFailure => "conversion_failed",
            _ => "platform_error",
        };
        if attempt < 3 {
            tracing::warn!(
                event = "cross_clipboard_publish_retry",
                stage,
                error_type = category,
                retry_ms = 100,
                "系统剪贴板操作失败，稍后重试"
            );
        } else {
            tracing::error!(
                event = "cross_clipboard_publish_failed",
                stage,
                error_type = category,
                published = false,
                "重试耗尽，未写入系统剪贴板"
            );
        }
    }
    Err("剪贴板被占用，请稍后重试".into())
}

impl Item {
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Settings {
    pub fn save_configuration(&self, path: &Path) -> Result<(), String> {
        let _lock = lock_configuration(path)?;
        // 用户明确保存时仍能修复无法解析的旧配置；合法的接收进度以最新磁盘值为准。
        let mut merged = Self::read_configuration(path, |error| {
            tracing::warn!(
                event = "cross_clipboard_configuration_invalid",
                path = %path.display(),
                line = error.line(),
                column = error.column(),
                "配置格式损坏，按本次明确保存的设置重新写入"
            );
            Ok(self.clone())
        })
        .map_err(|error| {
            tracing::warn!(
                event = "cross_clipboard_configuration_read_failed",
                path = %path.display(),
                %error,
                "无法核对最新接收进度，已停止保存"
            );
            format!("{error}。未保存设置，请稍后重试。")
        })?;
        if merged.repository != self.repository || merged.paused != self.paused {
            merged.revision = merged.revision.wrapping_add(1);
            merged.repository.clone_from(&self.repository);
            merged.paused = self.paused;
        }
        merged
            .save(path)
            .map_err(|error| format!("保存剪贴板配置失败：{error}"))
    }
}

fn lock_configuration(path: &Path) -> Result<File, String> {
    let parent = path.parent().ok_or("无法确定剪贴板配置目录")?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))
        .map_err(|error| error.to_string())?;
    FileExt::lock_exclusive(&lock).map_err(|error| error.to_string())?;
    Ok(lock)
}
