use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::Duration,
};

use windows_sys::{
    w,
    Win32::{
        Foundation::ERROR_SUCCESS,
        Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
        System::Registry::{
            RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_SUBKEY_WOW6464KEY,
        },
    },
};

use super::{
    local_path::{is_reparse, resolve_local_path},
    Transfer, UploadKind, CLIPBOARD_LEASE_NAME, CONFIRM_TIMEOUT, NEXT_OPERATION, PROCESS_TIMEOUT,
};
use crate::service::{check_platform, Lease};

/// 受管理通道中为红区粘贴板预留的唯一包名。
pub const CLIPBOARD_ZIP: &str = "jchtools_red_clipboard_v1.zip";
const PENDING_FILE: &str = ".greene-trans-clipboard.pending";
const INITIAL_GENERATION: u32 = 1;
const POLICY_ERROR: &str = "缺少 GreeneTrans 受管理通道及固定包名覆盖授权，未上传";
const STATE_ERROR: &str = "无法核实红区粘贴板上传状态，请检查本地状态目录";
const PENDING_ERROR: &str =
    "上一次 GreeneTrans 上传结果未知，须由管理员确认该请求已终结并提高受管理授权代次";
pub(super) const NAME_ERROR: &str = "红区粘贴板上传只允许使用预留的固定 ZIP 名称";

#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardFailure {
    NotStarted(String),
    Rejected(String),
    Unconfirmed(String),
}

impl ClipboardFailure {
    pub(super) fn into_reason(self) -> String {
        match self {
            Self::NotStarted(reason) | Self::Rejected(reason) | Self::Unconfirmed(reason) => reason,
        }
    }
}

pub(super) fn rejected(code: u16) -> ClipboardFailure {
    ClipboardFailure::Rejected(format!(
        "GreeneTrans 服务端拒绝本次固定包名上传（FTP {code}）"
    ))
}

/// 单一受管理发布者持有独占，直至后台停止此轮监听。
pub struct ClipboardTransfer {
    client: Transfer,
    pending_path: PathBuf,
    _lease: Lease,
}

impl ClipboardTransfer {
    /// `state_dir` 是该发布者跨后台重启使用的同一私有本地目录。
    pub fn configured(state_dir: &Path) -> Result<Self, String> {
        check_platform().map_err(|_| "红区粘贴板仅支持 Windows 11 x64")?;
        Self::configure_with(
            state_dir,
            CLIPBOARD_LEASE_NAME,
            managed_generation,
            Transfer::discover,
        )
    }

    #[cfg(feature = "realtest")]
    pub(super) fn configured_synthetic(state_dir: &Path) -> Result<Self, String> {
        Self::configure_guarded(
            state_dir,
            CLIPBOARD_LEASE_NAME,
            managed_generation,
            Transfer::discover,
            false,
        )
    }

    fn configure_with(
        state_dir: &Path,
        lease_name: &str,
        generation: impl FnOnce() -> Option<u32>,
        discover: impl FnOnce() -> Result<Transfer, String>,
    ) -> Result<Self, String> {
        Self::configure_guarded(state_dir, lease_name, generation, discover, true)
    }

    fn configure_guarded(
        state_dir: &Path,
        lease_name: &str,
        generation: impl FnOnce() -> Option<u32>,
        discover: impl FnOnce() -> Result<Transfer, String>,
        allow_advanced_generation: bool,
    ) -> Result<Self, String> {
        let read_recovery_generation = if allow_advanced_generation {
            Some(generation)
        } else {
            generation().ok_or(POLICY_ERROR)?;
            None
        };
        let lease = Lease::named(lease_name)
            .map_err(|_| "无法确认红区粘贴板本机独占状态")?
            .ok_or("本机已有红区粘贴板发布者，请停止后再启动")?;
        let state_dir = resolve_local_path(state_dir, true).map_err(|_| STATE_ERROR)?;
        if allow_advanced_generation {
            fs::create_dir_all(&state_dir).map_err(|_| STATE_ERROR)?;
        }
        let pending_path = state_dir.join(PENDING_FILE);
        let pending = match open_pending(&pending_path, allow_advanced_generation) {
            Ok((_, pending)) => pending,
            Err(error) if !allow_advanced_generation && error.kind() == io::ErrorKind::NotFound => {
                0
            }
            Err(_) => return Err(STATE_ERROR.into()),
        };
        if pending != 0
            && read_recovery_generation
                .is_none_or(|read| pending >= read().unwrap_or(INITIAL_GENERATION))
        {
            return Err(PENDING_ERROR.into());
        }
        Ok(Self {
            client: discover()?,
            pending_path,
            _lease: lease,
        })
    }

    /// `launch` may cancel before spawning; returning `Err` must mean no child
    /// was spawned. The supplied command is the discovered managed client.
    pub fn upload(
        &self,
        path: &Path,
        launch: impl FnOnce(&mut Command) -> io::Result<Child>,
    ) -> Result<(), ClipboardFailure> {
        self.upload_with(
            path,
            managed_generation,
            (PROCESS_TIMEOUT, CONFIRM_TIMEOUT),
            launch,
        )
    }

    fn upload_with(
        &self,
        path: &Path,
        generation: impl FnOnce() -> Option<u32>,
        timeouts: (Duration, Duration),
        launch: impl FnOnce(&mut Command) -> io::Result<Child>,
    ) -> Result<(), ClipboardFailure> {
        let operation_id = NEXT_OPERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let result = self.attempt(path, generation, timeouts, true, launch);
        let (outcome, reason) = match &result {
            Ok(()) => ("confirmed", None),
            Err(ClipboardFailure::NotStarted(reason)) => ("not_started", Some(reason.as_str())),
            Err(ClipboardFailure::Rejected(reason)) => ("rejected", Some(reason.as_str())),
            Err(ClipboardFailure::Unconfirmed(reason)) => ("unconfirmed", Some(reason.as_str())),
        };
        tracing::info!(
            operation_id,
            outcome,
            reason,
            "red_clipboard_greene_trans_result"
        );
        result
    }

    #[cfg(feature = "realtest")]
    pub(super) fn upload_synthetic(
        &self,
        path: &Path,
        launch: impl FnOnce(&mut Command) -> io::Result<Child>,
    ) -> Result<(), ClipboardFailure> {
        self.attempt(
            path,
            managed_generation,
            (PROCESS_TIMEOUT, CONFIRM_TIMEOUT),
            false,
            launch,
        )
    }

    fn attempt(
        &self,
        path: &Path,
        generation: impl FnOnce() -> Option<u32>,
        timeouts: (Duration, Duration),
        allow_advanced_generation: bool,
        launch: impl FnOnce(&mut Command) -> io::Result<Child>,
    ) -> Result<(), ClipboardFailure> {
        use ClipboardFailure::{NotStarted, Unconfirmed};
        if path.file_name().is_none_or(|name| name != CLIPBOARD_ZIP) {
            return Err(NotStarted(NAME_ERROR.into()));
        }
        if !allow_advanced_generation {
            let root = self
                .pending_path
                .parent()
                .ok_or_else(|| NotStarted(STATE_ERROR.into()))?;
            fs::create_dir_all(root).map_err(|_| NotStarted(STATE_ERROR.into()))?;
        }
        let (mut file, pending) =
            open_pending(&self.pending_path, true).map_err(|_| Unconfirmed(STATE_ERROR.into()))?;
        // 普通上传未配置策略时仍记录初始代次；结果未确认仍需管理员推进代次才能恢复。
        let generation = match generation() {
            Some(generation) => generation,
            None if allow_advanced_generation => INITIAL_GENERATION,
            None => return Err(NotStarted(POLICY_ERROR.into())),
        };
        if pending_blocks(pending, generation, allow_advanced_generation) {
            return Err(Unconfirmed(PENDING_ERROR.into()));
        }
        // Hold an unshared handle through completion and flush the generation
        // before invoking the command. A crash anywhere after this point blocks
        // the same generation, even if no outcome made it back to the UI.
        file.rewind()
            .and_then(|()| file.write_all(&generation.to_le_bytes()))
            .and_then(|()| file.sync_all())
            .map_err(|_| Unconfirmed(STATE_ERROR.into()))?;
        let result = self.client.invoke_with(
            Command::new(&self.client.tool),
            path,
            UploadKind::Clipboard,
            timeouts,
            launch,
        );
        if !matches!(result, Err(Unconfirmed(_))) {
            file.set_len(0)
                .and_then(|()| file.sync_all())
                .map_err(|_| Unconfirmed(STATE_ERROR.into()))?;
        }
        result
    }
}

fn pending_blocks(pending: u32, generation: u32, allow_advanced_generation: bool) -> bool {
    pending >= generation || (!allow_advanced_generation && pending != 0)
}

fn open_pending(path: &Path, create: bool) -> io::Result<(File, u32)> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let generation = match metadata.len() {
        0 => 0,
        4 => {
            let mut bytes = [0; 4];
            file.read_exact(&mut bytes)?;
            let generation = u32::from_le_bytes(bytes);
            if generation == 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            generation
        }
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    Ok((file, generation))
}

fn managed_generation() -> Option<u32> {
    let mut generation = 0u32;
    let mut length = u32::BITS / 8;
    // SAFETY: fixed UTF-16 names and writable DWORD and size for the duration of
    // this read. Only the 64-bit HKLM policy view and exact REG_DWORD are accepted.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Policies\JchTools\GreeneTrans"),
            w!("RedClipboardOverwriteGeneration"),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            (&raw mut generation).cast(),
            &raw mut length,
        )
    };
    (status == ERROR_SUCCESS && length == u32::BITS / 8 && generation != 0).then_some(generation)
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "realtest"))]
mod overwrite_guards {
    use super::pending_blocks;

    #[test]
    fn synthetic_upload_does_not_take_over_an_administrator_advanced_marker() {
        assert!(!pending_blocks(2, 3, true));
        assert!(pending_blocks(2, 3, false));
        assert!(pending_blocks(3, 3, false));
        assert!(!pending_blocks(0, 3, false));
    }
}
