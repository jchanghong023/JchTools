//! 复用当前 Windows 用户的受管理 GreeneTrans 客户端，不设置新的网络通道。

use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr,
    sync::{
        atomic::{AtomicU64, Ordering},
        LazyLock,
    },
    thread,
    time::{Duration, Instant},
};

use jchtools_foundation::logging;
use regex::bytes::Regex as BytesRegex;
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
    System::Threading::{WaitForSingleObject, CREATE_NO_WINDOW},
};

mod clipboard;
pub(crate) mod local_path;

const CLIPBOARD_LEASE_NAME: &str = r"Global\JchTools-RedZoneClipboard-v1";

#[derive(Clone, Copy)]
enum UploadKind {
    Forwarding,
    Clipboard,
}

enum ChildWait {
    Running,
    Exited(io::Result<std::process::ExitStatus>),
}

/// Poll the process handle separately from collecting the exit status; a
/// failed handle wait requires cleanup, an exited process does not.
trait LaunchedChild {
    fn pid(&self) -> u32;
    fn wait_step(&mut self, timeout: Duration) -> io::Result<ChildWait>;
    fn stop(&mut self) -> Option<i32>;
}

impl LaunchedChild for Child {
    fn pid(&self) -> u32 {
        self.id()
    }

    fn wait_step(&mut self, timeout: Duration) -> io::Result<ChildWait> {
        let wait_ms = u32::try_from(timeout.as_millis()).unwrap_or(250);
        // SAFETY: 子进程句柄在等待期间保持打开，超时值小于 INFINITE。
        match unsafe { WaitForSingleObject(self.as_raw_handle(), wait_ms) } {
            WAIT_OBJECT_0 => Ok(ChildWait::Exited(self.wait())),
            WAIT_TIMEOUT => Ok(ChildWait::Running),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn stop(&mut self) -> Option<i32> {
        stop_child(self)
    }
}

pub use clipboard::{ClipboardFailure, ClipboardTransfer, CLIPBOARD_ZIP};
use crate::{Cause, Failure};

/// 保留通道实际结果；只有黄区转发使用故障原因选择提醒和恢复时机。
#[derive(Debug, PartialEq, Eq)]
pub(super) struct UploadFailure(pub(super) Cause, pub(super) ClipboardFailure);
pub const CLIPBOARD_UPLOAD_INTERVAL: Duration = Duration::from_secs(5);
use local_path::{final_path, is_reparse, resolve_local_path, same_path, verified_local_file};

const IO_BUFFER_BYTES: usize = 64 * 1024;

pub(super) fn regex_literal<T>(result: Result<T, regex::Error>) -> T {
    // 这里只编译源码中固定的表达式，失败表示代码写错，而不是输入有误。
    match result {
        Ok(regex) => regex,
        Err(error) => panic!("固定的正则表达式无效：{error}"),
    }
}

const PROCESS_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(180);
const CONFIRM_POLL: Duration = Duration::from_millis(250);
const LOG_ERROR: &str = "无法读取 GreeneTrans 日志，请检查当前用户的客户端配置";
const CHILD_CLEANUP_UNCONFIRMED: &str =
    "无法确认 GreeneTrans 上传工具已清理，上传可能已生效且不重发";
static NEXT_OPERATION: AtomicU64 = AtomicU64::new(1);

fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY},
    };

    let mut value = ptr::null_mut();
    // SAFETY: 系统目录 ID 和输出槽有效；不创建目录，也不要求存在。
    let result = unsafe {
        SHGetKnownFolderPath(
            id,
            KF_FLAG_DONT_VERIFY as u32,
            ptr::null_mut(),
            &raw mut value,
        )
    };
    let path = if result >= 0 && !value.is_null() {
        let mut len = 0;
        // SAFETY: 成功返回的是 CoTaskMem 分配的以零结尾的 UTF-16 字符串。
        while unsafe { *value.wrapping_add(len) } != 0 {
            len += 1;
        }
        // SAFETY: 上一步得到实际长度；输出缓冲区尚未释放。
        let data = unsafe { std::slice::from_raw_parts(value, len) };
        Some(PathBuf::from(OsString::from_wide(data)))
    } else {
        None
    };
    // SAFETY: 输出指针由当前调用所有，允许为空。
    unsafe { CoTaskMemFree(value.cast()) };
    path
}

#[derive(Clone)]
pub(super) struct Transfer {
    tool: PathBuf,
    log: PathBuf,
}

impl Transfer {
    pub(super) fn configured() -> Result<Self, Failure> {
        Self::configured_with(Self::discover)
    }

    fn configured_with(discover: impl FnOnce() -> Result<Self, Failure>) -> Result<Self, Failure> {
        let operation_id = NEXT_OPERATION.fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            operation_id,
            component = "welink_forwarding",
            peer = "GreeneTrans",
            stage = "configure",
            folder_source = "Windows_known_folders",
            "welink_transfer_request"
        );
        match discover() {
            Ok(transfer) => {
                tracing::info!(operation_id, component = "welink_forwarding", peer = "GreeneTrans", stage = "configure", outcome = "local_ready", destination_visibility = "not_exposed_by_client", program = %transfer.tool.display(), log = %transfer.log.display(), "welink_transfer_result");
                Ok(transfer)
            }
            Err(reason) => {
                tracing::error!(
                    operation_id,
                    component = "welink_forwarding",
                    peer = "GreeneTrans",
                    stage = "configure",
                    outcome = "rejected",
                    reason = %reason,
                    "welink_transfer_result"
                );
                Err(reason)
            }
        }
    }

    fn discover() -> Result<Self, Failure> {
        Self::discover_in(known_folder, || env::var_os("APPDATA").map(PathBuf::from))
    }

    fn discover_in(
        mut folder: impl FnMut(&windows_sys::core::GUID) -> Option<PathBuf>,
        inherited_appdata: impl FnOnce() -> Option<PathBuf>,
    ) -> Result<Self, Failure> {
        use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFilesX86, FOLDERID_RoamingAppData};

        let installed = folder(&FOLDERID_ProgramFilesX86)
            .ok_or_else(|| Cause::TransferInstall.failure("无法定位 Windows 的 GreeneTrans 安装目录"))?;
        let appdata = folder(&FOLDERID_RoamingAppData)
            .ok_or_else(|| Cause::TransferLog.failure("当前用户的应用数据目录不可用，无法读取 GreeneTrans 日志"))?;
        let inherited = inherited_appdata();
        Self::in_folders(&installed, &appdata, inherited.as_deref())
    }

    fn in_folders(
        installed: &Path,
        appdata: &Path,
        inherited_appdata: Option<&Path>,
    ) -> Result<Self, Failure> {
        const INSTALL_ERROR: &str = "未找到本地安装的 GreeneTrans 客户端，请检查受管理安装";
        const PROFILE_ERROR: &str =
            "托盘后台的应用数据目录与当前 Windows 用户不一致，请退出整个工具箱后重新打开";
        let tool = installed
            .join("GreeneTransClient")
            .join("GreeneTransClientTool.exe");
        let tool = verified_local_file(&tool).map_err(|_| Cause::TransferInstall.failure(INSTALL_ERROR))?;
        let log_path =
            |root: &Path| resolve_local_path(&root.join("GreeneTrans").join("log.txt"), true);
        let log = log_path(appdata).map_err(|_| Cause::TransferLog.failure(LOG_ERROR))?;
        let inherited = inherited_appdata
            .and_then(|folder| log_path(folder).ok())
            .ok_or_else(|| Cause::TransferProfile.failure(PROFILE_ERROR))?;
        if !same_path(&log, &inherited) {
            return Err(Cause::TransferProfile.failure(PROFILE_ERROR));
        }
        // 允许首次使用时还没有日志；目录、不可读文件等不可用状态在采集前拒绝。
        open_log(&log, false).map_err(|_| Cause::TransferLog.failure(LOG_ERROR))?;
        Ok(Self { tool, log })
    }

    pub(super) fn upload(
        &self,
        zip: &Path,
        launch: impl FnOnce(&mut Command) -> io::Result<Child>,
    ) -> Result<(), UploadFailure> {
        self.invoke_with(zip, UploadKind::Forwarding, (PROCESS_TIMEOUT, CONFIRM_TIMEOUT), launch)
    }

    #[cfg(test)]
    fn forwarding_upload<C: LaunchedChild>(
        &self,
        zip: &Path,
        timeouts: (Duration, Duration),
        launch: impl FnOnce(&mut Command) -> io::Result<C>,
    ) -> Result<(), String> {
        self.invoke_with(zip, UploadKind::Forwarding, timeouts, launch)
            .map_err(|failure| failure.1.into_reason())
    }

    fn invoke_with<C: LaunchedChild>(
        &self,
        zip: &Path,
        kind: UploadKind,
        timeouts: (Duration, Duration),
        launch: impl FnOnce(&mut Command) -> io::Result<C>,
    ) -> Result<(), UploadFailure> {
        self.invoke_attempt(zip, kind, timeouts, launch, NEXT_OPERATION.fetch_add(1, Ordering::Relaxed))
    }

    fn invocation_lease(log: &Path) -> Result<Option<crate::service::Lease>, String> {
        use crate::service::Lease;
        #[cfg(not(test))]
        {
            let _ = log;
            Lease::named(r"Global\JchTools-GreeneTransInFlight-v1")
        }
        #[cfg(test)]
        {
            use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
            let hash = BuildHasherDefault::<DefaultHasher>::new().hash_one(log);
            Lease::named(&format!(r"Local\JchTools-GreeneTrans-test-{hash:016x}"))
        }
    }

    fn invoke_attempt<C: LaunchedChild>(
        &self,
        zip: &Path,
        kind: UploadKind,
        (process_timeout, confirm_timeout): (Duration, Duration),
        launch: impl FnOnce(&mut Command) -> io::Result<C>,
        operation_id: u64,
    ) -> Result<(), UploadFailure> {
        let forwarding_mode = matches!(kind, UploadKind::Forwarding);
        let component = if forwarding_mode { "welink_forwarding" } else { "red_zone_clipboard" };
        let started = Instant::now();
        tracing::info!(
            operation_id,
            attempt = 1,
            component,
            peer = "GreeneTrans",
            stage = "upload",
            program = "GreeneTransClientTool.exe",
            arguments = "-r <ZIP> -h",
            process_timeout_ms = u64::try_from(process_timeout.as_millis()).unwrap_or(u64::MAX),
            confirm_timeout_ms = u64::try_from(confirm_timeout.as_millis()).unwrap_or(u64::MAX),
            "greene_trans_upload_request"
        );
        macro_rules! failed {
            ($class:ident, $cause:ident, $stage:literal, $kind:literal, $error:expr, $ ($fields:tt)*) => {{
                tracing::warn!(operation_id, attempt = 1, component, peer = "GreeneTrans", stage = $stage, outcome = $kind, elapsed_ms = logging::elapsed_ms(started), $ ($fields)* "greene_trans_upload_result");
                return Err(UploadFailure(Cause::$cause, ClipboardFailure::$class($error.to_string())));
            }};
        }
        let zip = match verified_local_file(zip) {
            Ok(path) => path,
            Err(error) => failed!(
                NotStarted, Storage,
                "prepare",
                "path_error",
                "GreeneTrans 待发包路径不可用",
                os_code = error.raw_os_error(),
            ),
        };
        let Some(filename) = zip.file_name().and_then(OsStr::to_str) else {
            failed!(
                NotStarted, Storage,
                "prepare",
                "filename_error",
                "GreeneTrans 待发包名称不可用",
            );
        };
        if matches!(kind, UploadKind::Clipboard) && filename != CLIPBOARD_ZIP {
            failed!(NotStarted, Storage, "prepare", "unexpected_name", clipboard::NAME_ERROR,);
        }
        // 两项功能的日志快照、实际提交、回执核实使用同一个整机独占。
        let _lease = match Self::invocation_lease(&self.log) {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                tracing::info!(operation_id, component, peer = "GreeneTrans", stage = "reserve", outcome = "busy", "greene_trans_upload_result");
                return Err(UploadFailure(Cause::Upload, ClipboardFailure::Deferred("GreeneTrans 正在处理其他上传，等待后重试")));
            }
            Err(error) => failed!(NotStarted, Upload, "reserve", "lease_error", error,),
        };
        // 黄区只记录新增日志起点，红区仍要求旧事务已结束。
        let mut receipt = match UploadConfirmation::at_boundary(&self.log, filename, !forwarding_mode) {
            Ok(receipt) => receipt,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                failed!(
                    NotStarted, Upload,
                    "snapshot_log",
                    "boundary_unverified",
                    if forwarding_mode {
                        "无法核实 GreeneTrans 日志起点，待发包已保留"
                    } else {
                        "无法确定 GreeneTrans 日志起点是否无其他在途上传"
                    },
                );
            }
            Err(error) => failed!(
                NotStarted, TransferLog,
                "snapshot_log",
                "log_error",
                LOG_ERROR,
                os_code = error.raw_os_error(),
            ),
        };
        let Some(batch_directory) = zip.parent() else {
            failed!(
                NotStarted, Storage,
                "prepare",
                "cwd_error",
                "GreeneTrans 待发包目录不可用",
            );
        };
        // OMP 后台在自身状态目录启动客户端，和待上传的包在同一目录。
        let mut command = Command::new(&self.tool);
        command
            .arg("-r")
            .arg(&zip)
            .arg("-h")
            .current_dir(batch_directory)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for name in [
            "WELINK_DB_KEY",
            "OMP_YELLOW_INSTANCE",
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            command.env_remove(name);
        }
        let mut child = match launch(&mut command) {
            Ok(child) => child,
            Err(error) if !forwarding_mode && error.kind() == io::ErrorKind::WouldBlock => {
                tracing::warn!(operation_id, component, peer = "GreeneTrans", stage = "spawn", outcome = "clipboard_busy", "greene_trans_upload_result");
                return Err(UploadFailure(Cause::Upload, ClipboardFailure::ClipboardBusy));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => failed!(
                NotStarted, Other,
                "spawn",
                "cancelled",
                "上传在启动前已停止",
            ),
            Err(error) => failed!(
                NotStarted, TransferInstall,
                "spawn",
                "spawn_error",
                "无法启动 GreeneTrans，请检查受管理的客户端安装",
                os_code = error.raw_os_error(),
            ),
        };
        let pid = child.pid();
        tracing::info!(
            operation_id,
            component,
            peer = "GreeneTrans",
            stage = "spawn",
            outcome = "started",
            pid,
            "greene_trans_upload_progress"
        );
        let process_deadline = Instant::now() + process_timeout;
        let status = loop {
            let remaining = process_deadline.saturating_duration_since(Instant::now());
            match child.wait_step(remaining.min(CONFIRM_POLL)) {
                Ok(ChildWait::Exited(Ok(status))) => break status,
                Ok(ChildWait::Exited(Err(error))) => failed!(
                    Unconfirmed, Upload,
                    "exit",
                    "wait_error",
                    "无法确认 GreeneTrans 上传工具的退出结果",
                    pid,
                    os_code = error.raw_os_error(),
                ),
                Ok(ChildWait::Running) if remaining.is_zero() => {
                    let cleanup_os_code = child.stop();
                    failed!(
                        Unconfirmed, Upload,
                        "exit",
                        "process_timeout",
                        if !forwarding_mode && cleanup_os_code.is_some() {
                            CHILD_CLEANUP_UNCONFIRMED
                        } else if !forwarding_mode {
                            "GreeneTrans 上传工具超时，上传结果未知"
                        } else {
                            "GreeneTrans 上传工具超时，待发包已保留"
                        },
                        pid,
                        cleanup_os_code,
                    );
                }
                Ok(ChildWait::Running) => {
                    // 仅查元数据，不用读权限句柄争抢正在写入的日志。
                    if forwarding_mode {
                        receipt.observe_empty_log(&self.log);
                    }
                }
                Err(error) => {
                    let cleanup_os_code = child.stop();
                    failed!(
                        Unconfirmed, Upload,
                        "exit",
                        "wait_error",
                        if !forwarding_mode && cleanup_os_code.is_some() {
                            CHILD_CLEANUP_UNCONFIRMED
                        } else {
                            "无法确认 GreeneTrans 上传工具的退出结果"
                        },
                        pid,
                        os_code = error.raw_os_error(),
                        cleanup_os_code,
                    );
                }
            }
        };
        let exit_code = status.code();
        tracing::info!(
            operation_id,
            component,
            peer = "GreeneTrans",
            stage = "exit",
            outcome = "exited",
            pid,
            exit_code,
            "greene_trans_upload_progress"
        );
        let deadline = Instant::now() + confirm_timeout;
        while Instant::now() < deadline {
            match receipt.read_receipt(&self.log, deadline) {
                Ok(Some(Receipt::Confirmed)) if status.success() => {
                    tracing::info!(
                        operation_id,
                        component,
                        peer = "GreeneTrans",
                        stage = "confirmation",
                        outcome = "confirmed",
                        ftp_code = 226,
                        pid,
                        elapsed_ms = logging::elapsed_ms(started),
                        "greene_trans_upload_result"
                    );
                    return Ok(());
                }
                Ok(Some(Receipt::Confirmed)) => break,
                Ok(Some(Receipt::Rejected(code))) => failed!(
                    Rejected, Upload,
                    "confirmation",
                    "rejected",
                    if forwarding_mode {
                        format!("GreeneTrans 服务端拒绝本批上传（FTP {code}），待发包已保留")
                    } else {
                        clipboard::rejected(code).into_reason()
                    },
                    ftp_code = code,
                    exit_code,
                    pid,
                    decision = if forwarding_mode { "preserve_queue" } else { "discard_attempt" },
                ),
                Ok(None) => thread::sleep(
                    CONFIRM_POLL.min(deadline.saturating_duration_since(Instant::now())),
                ),
                Err(error) if log_is_busy(&error) => {
                    thread::sleep(
                        CONFIRM_POLL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidData => failed!(
                    Unconfirmed, Upload,
                    "confirmation",
                    "log_generation_unverified",
                    if !forwarding_mode {
                        "无法将 GreeneTrans 新日志归属到本次上传"
                    } else {
                        "无法核实本次 GreeneTrans 新日志，待发包已保留"
                    },
                    pid,
                ),
                Err(error) => failed!(
                    Unconfirmed, TransferLog,
                    "confirmation",
                    "log_error",
                    LOG_ERROR,
                    pid,
                    os_code = error.raw_os_error(),
                ),
            }
        }
        if !status.success() {
            failed!(
                Unconfirmed, Upload,
                "confirmation",
                "nonzero_exit_without_rejection",
                "GreeneTrans 上传工具失败，请检查客户端",
                pid,
                exit_code,
            );
        }
        failed!(
            Unconfirmed, Upload,
            "confirmation",
            "confirmation_timeout",
            if !forwarding_mode {
                "GreeneTrans 上传确认超时，上传结果未知"
            } else {
                "GreeneTrans 上传确认超时，待发包已保留"
            },
            pid,
        );
    }
}

fn stop_child(child: &mut Child) -> Option<i32> {
    child
        .kill()
        .and_then(|()| child.wait())
        .err()
        .and_then(|error| error.raw_os_error())
}

fn log_is_busy(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    error.raw_os_error().is_some_and(|code| {
        matches!(
            code.cast_unsigned(),
            ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION
        )
    })
}

fn open_log(path: &Path, metadata_only: bool) -> io::Result<Option<(File, Metadata)>> {
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    if metadata_only {
        options.access_mode(0);
    }
    match options.open(path) {
        Ok(file) => {
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || is_reparse(&metadata)
                || !final_path(&file).is_some_and(|real| same_path(path, &real))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid managed log path",
                ));
            }
            Ok(Some((file, metadata)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LogIdentity {
    volume: u32,
    index: (u32, u32),
}

fn log_identity(log: &File) -> io::Result<LogIdentity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The file and writable information struct are valid for the call.
    if unsafe { GetFileInformationByHandle(log.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(LogIdentity {
        volume: info.dwVolumeSerialNumber,
        index: (info.nFileIndexHigh, info.nFileIndexLow),
    })
}

const LOG_BOUNDARY_BYTES: usize = 32;

fn bounded_len(len: u64, limit: usize) -> usize {
    usize::try_from(len).map_or(limit, |len| len.min(limit))
}

fn log_boundary(log: &mut File, offset: u64) -> io::Result<[u8; LOG_BOUNDARY_BYTES]> {
    let mut bytes = [0; LOG_BOUNDARY_BYTES];
    let count = bounded_len(offset, bytes.len());
    if count != 0 {
        log.seek(SeekFrom::Start(offset - count as u64))?;
        log.read_exact(&mut bytes[LOG_BOUNDARY_BYTES - count..])?;
    }
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Receipt {
    Confirmed,
    Rejected(u16),
}

#[derive(Default)]
struct ClipboardReceipt {
    discard_prefix: bool,
    transfer: bool,
    listing: bool,
    data_open: bool,
    terminal: Option<Receipt>,
    reusable_batch: bool,
    connection: Option<(u64, u64)>,
}

impl ClipboardReceipt {
    fn scan(&mut self, line: &[u8], filename: &[u8]) -> io::Result<()> {
        if self.discard_prefix {
            self.discard_prefix = false;
            return Ok(());
        }
        let (header, line) = protocol_record(line);
        let connection = header.map(connection_identity).transpose()?;
        if self.reusable_batch {
            self.scan_reusable_batch(line, filename, connection);
            return Ok(());
        }
        if data_command().is_match(line) {
            // 固定包名覆盖前允许独立的目录查询，不允许重叠事务或第二次上传。
            if self.transfer || self.listing {
                return Err(unattributable_log());
            }
            self.connection = connection;
            let command = line.split(u8::is_ascii_whitespace).next();
            if matches!(command, Some(b"MLSD" | b"LIST" | b"NLST")) {
                self.listing = true;
            } else if line.strip_prefix(b"STOR ") == Some(filename) {
                self.transfer = true;
            } else {
                return Err(unattributable_log());
            }
        } else if self.transfer || self.listing {
            if self.connection != connection && ftp_reply().is_match(line) {
                return Err(unattributable_log());
            }
            match line {
                _ if self.listing && self.data_open && completed_reply(line) => {
                    self.listing = false;
                    self.data_open = false;
                    self.connection = None;
                }
                b"226 Transfer complete." if self.terminal.is_none() && self.data_open => {
                    self.terminal = Some(Receipt::Confirmed);
                }
                [b'1', b'2', b'5', b' ', ..] | [b'1', b'5', b'0', b' ', ..]
                    if self.terminal.is_none() && !self.data_open =>
                {
                    self.data_open = true;
                }
                [a @ (b'4' | b'5'), b @ b'0'..=b'9', c @ b'0'..=b'9', b' ', ..]
                    if self.transfer && !self.data_open && self.terminal.is_none()
                        && matches!(&line[..3], b"425" | b"450" | b"451" | b"452" | b"532" | b"550" | b"552" | b"553") =>
                {
                    let code = u16::from(a - b'0') * 100
                        + u16::from(b - b'0') * 10
                        + u16::from(c - b'0');
                    self.terminal = Some(Receipt::Rejected(code));
                }
                _ if ftp_reply().is_match(line) && self.terminal.is_none() => {
                    return Err(unattributable_log());
                }
                _ if ftp_data_reply().is_match(line) => return Err(unattributable_log()),
                _ => {}
            }
        } else if ftp_data_reply().is_match(line) {
            return Err(unattributable_log());
        }
        Ok(())
    }

    /// 转发批次：客户端覆盖已存在的同名文件前会先列目录，日志又按缓冲成批落盘，
    /// 因此观察窗口里可能出现旧事务的命令与回执。只有本批 STOR 之后的数据连接
    /// 与其 226 才能确认本批，其余一律忽略；缺少数据连接的 226 不属于本批。
    fn scan_reusable_batch(
        &mut self,
        line: &[u8],
        filename: &[u8],
        connection: Option<(u64, u64)>,
    ) {
        // 同批重试可能已经换了连接；从本次 STOR 重新归属，不等旧连接收尾。
        if line.strip_prefix(b"STOR ") == Some(filename) {
            self.transfer = true;
            self.connection = connection;
            self.data_open = false;
            self.terminal = None;
            return;
        }
        if !self.transfer || self.terminal.is_some() {
            return;
        }
        if self.connection != connection {
            // 明确来自另一连接的记录不干扰本批；混入无身份协议记录时无法继续归属。
            if (self.connection.is_none() || connection.is_none())
                && (data_command().is_match(line) || ftp_reply().is_match(line))
            {
                self.transfer = false;
            }
            return;
        }
        if data_command().is_match(line) {
            self.transfer = false;
            return;
        }
        match line {
            b"226 Transfer complete." if self.data_open => {
                self.terminal = Some(Receipt::Confirmed);
            }
            [b'1', b'2', b'5', b' ', ..] | [b'1', b'5', b'0', b' ', ..]
                if !self.data_open =>
            {
                self.data_open = true;
            }
            // 旧事务迟到的完成记录不能替代本批的数据连接。
            b"226 Transfer complete." => {}
            [a @ (b'4' | b'5'), b @ b'0'..=b'9', c @ b'0'..=b'9', b' ', ..]
                if !self.data_open
                    && matches!(
                        &line[..3],
                        b"425" | b"450" | b"451" | b"452" | b"532" | b"550" | b"552" | b"553"
                    ) =>
            {
                let code =
                    u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0');
                self.terminal = Some(Receipt::Rejected(code));
            }
            _ if ftp_reply().is_match(line) => {
                self.transfer = false;
                self.data_open = false;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
fn clipboard_protocol_record(line: &[u8]) -> &[u8] {
    protocol_record(line).1
}

fn connection_identity(header: &[u8]) -> io::Result<(u64, u64)> {
    // 日志头已由正则限定为 ASCII，数字越界时不能降级为无身份记录。
    let mut fields = std::str::from_utf8(header)
        .map_err(|_| unattributable_log())?
        .split_ascii_whitespace()
        .skip(2);
    let mut number = || {
        fields
            .next()
            .and_then(|field| field.parse().ok())
            .ok_or_else(unattributable_log)
    };
    Ok((number()?, number()?))
}

fn protocol_record(line: &[u8]) -> (Option<&[u8]>, &[u8]) {
    // 先去掉日期、时间、进程号和连接号，避免把三位进程号当作回执。
    static HEADER: LazyLock<BytesRegex> = LazyLock::new(|| {
        regex_literal(BytesRegex::new(
            r"(?-u)^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d +\d+ +\d+ +",
        ))
    });
    let line = line.trim_ascii();
    let header = HEADER.find(line);
    let line = header.map_or(line, |header| &line[header.end()..]);
    // 状态行不是协议记录；例如「传输了 264,125 字节」不能开启数据连接。
    if line.starts_with("状态:".as_bytes()) || line.starts_with(b"Status:") {
        return (None, b"");
    }
    let command = data_command()
        .find(line)
        .map_or(line.len(), |event| event.start());
    let reply = ftp_reply()
        .find(line)
        .map_or(line.len(), |event| event.start());
    // 取第一个协议字段，避免跳过前面的异常回执或其他数据命令。
    let start = command.min(reply);
    let record = if start == line.len() { line } else { &line[start..] };
    (header.map(|header| header.as_bytes()), record)
}

fn unattributable_log() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "无法核实本次 GreeneTrans 日志")
}

// 事务结束不等于目标上传成功；目录查询等命令的完成文本可以不同。
fn completed_reply(line: &[u8]) -> bool {
    line.starts_with(b"226 ") || line.starts_with(b"250 ")
}

fn failed_reply(line: &[u8]) -> bool {
    matches!(line, [b'4' | b'5', b'0'..=b'9', b'0'..=b'9', b' ', ..])
}

fn ftp_reply() -> &'static BytesRegex {
    static REPLY: LazyLock<BytesRegex> =
        LazyLock::new(|| regex_literal(BytesRegex::new(r"(?-u)\b[1-5]\d\d[ -]")));
    &REPLY
}

fn ftp_data_reply() -> &'static BytesRegex {
    static REPLY: LazyLock<BytesRegex> =
        LazyLock::new(|| regex_literal(BytesRegex::new(r"(?-u)\b(125|150|226|4\d\d|5\d\d)[ -]")));
    &REPLY
}

fn check_log_boundary(log: &mut File, end: u64) -> io::Result<()> {
    if end == 0 {
        return Ok(());
    }
    // 按进程和连接核对窗口内仍在途的事务，另一连接的完成不能解除阻塞。
    let mut tail = [0; 4 * 1024];
    let count = bounded_len(end, tail.len());
    let start = end - count as u64;
    log.seek(SeekFrom::Start(start))?;
    log.read_exact(&mut tail[..count])?;
    let mut lines = tail[..count].split(|byte| *byte == b'\n');
    if start != 0 {
        lines.next();
    }
    let mut open = std::collections::HashSet::new();
    for line in lines {
        let (header, line) = protocol_record(line);
        let connection = header.map(connection_identity).transpose()?;
        if data_command().is_match(line)
            || matches!(
                line,
                [b'1', b'2', b'5', b' ', ..] | [b'1', b'5', b'0', b' ', ..]
            )
        {
            open.insert(connection);
        } else if completed_reply(line) || failed_reply(line) {
            open.remove(&connection);
        }
    }
    if !open.is_empty() {
        return Err(unattributable_log());
    }
    Ok(())
}

struct UploadConfirmation<'a> {
    identity: Option<LogIdentity>,
    boundary: [u8; LOG_BOUNDARY_BYTES],
    offset: u64,
    receipt: ClipboardReceipt,
    partial: Vec<u8>,
    buffer: Vec<u8>,
    filename: &'a [u8],
}

impl<'a> UploadConfirmation<'a> {
    #[cfg(test)]
    fn start(path: &Path, filename: &'a str) -> io::Result<Self> {
        Self::at_boundary(path, filename, false)
    }

    fn at_boundary(path: &Path, filename: &'a str, check_boundary: bool) -> io::Result<Self> {
        let (identity, boundary, offset) = match open_log(path, false)? {
            Some((mut log, metadata)) => {
                let offset = metadata.len();
                if check_boundary {
                    check_log_boundary(&mut log, offset)?;
                }
                (
                    Some(log_identity(&log)?),
                    log_boundary(&mut log, offset)?,
                    offset,
                )
            }
            None => (None, [0; LOG_BOUNDARY_BYTES], 0),
        };
        Ok(Self {
            identity,
            boundary,
            offset,
            receipt: ClipboardReceipt {
                reusable_batch: !check_boundary,
                discard_prefix: offset != 0 && boundary.last() != Some(&b'\n'),
                ..ClipboardReceipt::default()
            },
            partial: Vec::new(),
            buffer: Vec::new(),
            filename: filename.as_bytes(),
        })
    }

    fn reset_empty(&mut self, identity: LogIdentity) {
        self.identity = Some(identity);
        self.offset = 0;
        self.boundary = [0; LOG_BOUNDARY_BYTES];
        self.partial.clear();
        self.receipt = ClipboardReceipt {
            reusable_batch: self.receipt.reusable_batch,
            ..ClipboardReceipt::default()
        };
    }

    fn observe_empty_log(&mut self, path: &Path) {
        let Ok(Some((file, metadata))) = open_log(path, true) else {
            return;
        };
        if metadata.len() == 0 {
            if let Ok(identity) = log_identity(&file) {
                self.reset_empty(identity);
            }
        }
    }

    #[cfg(test)]
    fn read(&mut self, path: &Path, deadline: Instant) -> io::Result<bool> {
        self.read_receipt(path, deadline)
            .map(|receipt| receipt == Some(Receipt::Confirmed))
    }

    fn read_receipt(&mut self, path: &Path, deadline: Instant) -> io::Result<Option<Receipt>> {
        // Don't keep a read handle across the child invocation or between polls:
        // the managed client owns log writing and may need exclusive access.
        let Some((mut log, metadata)) = open_log(path, false)? else {
            return if self.identity.is_some() {
                Err(unattributable_log())
            } else {
                Ok(None)
            };
        };
        let identity = log_identity(&log)?;
        let end = metadata.len();
        let replaced = self.identity.is_some_and(|previous| identity != previous);
        // 快照前不存在日志时，之后出现的文件必然是新建的；是否属于本批由回执
        // 内容决定，不再比较创建时间与当前时钟（Windows 创建时间有抖动）。
        if replaced || end < self.offset {
            return Err(unattributable_log());
        }
        if log_boundary(&mut log, self.offset)? != self.boundary {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "日志被替换或缩短，无法证明新增范围",
            ));
        }
        self.identity = Some(identity);
        if self.offset < end {
            self.buffer.resize(IO_BUFFER_BYTES, 0);
        }
        while self.offset < end {
            if Instant::now() >= deadline {
                break;
            }
            let limit = bounded_len(end - self.offset, self.buffer.len());
            let count = log.read(&mut self.buffer[..limit])?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "managed log changed",
                ));
            }
            self.offset += count as u64;
            for part in self.buffer[..count].split_inclusive(|byte| *byte == b'\n') {
                if self.partial.len() + part.len() > IO_BUFFER_BYTES {
                    return Err(unattributable_log());
                }
                if part.last() == Some(&b'\n') {
                    let line = if self.partial.is_empty() {
                        part
                    } else {
                        self.partial.extend_from_slice(part);
                        &self.partial
                    };
                    self.receipt.scan(line, self.filename)?;
                    self.partial.clear();
                } else {
                    self.partial.extend_from_slice(part);
                }
            }
        }
        self.boundary = log_boundary(&mut log, self.offset)?;
        if self.offset != end {
            return Ok(None);
        }
        Ok(self.receipt.terminal.filter(|_| self.partial.is_empty()))
    }
}

fn data_command() -> &'static BytesRegex {
    static COMMAND: LazyLock<BytesRegex> = LazyLock::new(|| {
        regex_literal(BytesRegex::new(
            r"(?-u)\b(STOR|STOU|RETR|LIST|NLST|MLSD|APPE|ABOR)(?:[ \t]+([^\s]+)|[\s]|$)",
        ))
    });
    &COMMAND
}

#[cfg(test)]
#[path = "transfer/tests.rs"]
mod tests;
