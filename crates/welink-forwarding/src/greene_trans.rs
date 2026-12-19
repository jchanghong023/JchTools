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
    pub(super) fn configured() -> Result<Self, String> {
        Self::configured_with(Self::discover)
    }

    fn configured_with(discover: impl FnOnce() -> Result<Self, String>) -> Result<Self, String> {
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
                    reason = reason.as_str(),
                    "welink_transfer_result"
                );
                Err(reason)
            }
        }
    }

    fn discover() -> Result<Self, String> {
        Self::discover_in(known_folder, || env::var_os("APPDATA").map(PathBuf::from))
    }

    fn discover_in(
        mut folder: impl FnMut(&windows_sys::core::GUID) -> Option<PathBuf>,
        inherited_appdata: impl FnOnce() -> Option<PathBuf>,
    ) -> Result<Self, String> {
        use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFilesX86, FOLDERID_RoamingAppData};

        let installed =
            folder(&FOLDERID_ProgramFilesX86).ok_or("无法定位 Windows 的 GreeneTrans 安装目录")?;
        let appdata = folder(&FOLDERID_RoamingAppData)
            .ok_or("当前用户的应用数据目录不可用，无法读取 GreeneTrans 日志")?;
        let inherited = inherited_appdata();
        Self::in_folders(&installed, &appdata, inherited.as_deref())
    }

    fn in_folders(
        installed: &Path,
        appdata: &Path,
        inherited_appdata: Option<&Path>,
    ) -> Result<Self, String> {
        const INSTALL_ERROR: &str = "未找到本地安装的 GreeneTrans 客户端，请检查受管理安装";
        const PROFILE_ERROR: &str =
            "托盘后台的应用数据目录与当前 Windows 用户不一致，请退出整个工具箱后重新打开";
        let tool = installed
            .join("GreeneTransClient")
            .join("GreeneTransClientTool.exe");
        let tool = verified_local_file(&tool).map_err(|_| INSTALL_ERROR)?;
        let log_path =
            |root: &Path| resolve_local_path(&root.join("GreeneTrans").join("log.txt"), true);
        let log = log_path(appdata).map_err(|_| LOG_ERROR)?;
        let inherited = inherited_appdata
            .ok_or(PROFILE_ERROR)
            .and_then(|folder| log_path(folder).map_err(|_| PROFILE_ERROR))?;
        if !same_path(&log, &inherited) {
            return Err(PROFILE_ERROR.into());
        }
        // 允许首次使用时还没有日志；目录、不可读文件等不可用状态在采集前拒绝。
        open_log(&log, false).map_err(|_| LOG_ERROR)?;
        Ok(Self { tool, log })
    }

    pub(super) fn upload(&self, zip: &Path) -> Result<(), String> {
        self.forwarding_upload(zip, (PROCESS_TIMEOUT, CONFIRM_TIMEOUT), Command::spawn)
    }

    fn forwarding_upload<C: LaunchedChild>(
        &self,
        zip: &Path,
        timeouts: (Duration, Duration),
        launch: impl FnOnce(&mut Command) -> io::Result<C>,
    ) -> Result<(), String> {
        self.invoke_with(zip, UploadKind::Forwarding, timeouts, launch)
            .map_err(ClipboardFailure::into_reason)
    }

    fn invoke_with<C: LaunchedChild>(
        &self,
        zip: &Path,
        kind: UploadKind,
        (process_timeout, confirm_timeout): (Duration, Duration),
        launch: impl FnOnce(&mut Command) -> io::Result<C>,
    ) -> Result<(), ClipboardFailure> {
        let strict_receipt = !matches!(kind, UploadKind::Forwarding);
        let started = Instant::now();
        let operation_id = NEXT_OPERATION.fetch_add(1, Ordering::Relaxed);
        if !strict_receipt {
            let process_timeout_ms = u64::try_from(process_timeout.as_millis()).unwrap_or(u64::MAX);
            tracing::info!(
                operation_id,
                component = "welink_forwarding",
                peer = "GreeneTrans",
                stage = "upload",
                program = %self.tool.display(),
                arguments = "-r <待发 ZIP> -h",
                environment = "background_process_inherited_without_db_key_and_worker_overrides",
                process_timeout_ms,
                confirm_timeout_ms = u64::try_from(confirm_timeout.as_millis()).unwrap_or(u64::MAX),
                "welink_transfer_request"
            );
        }
        macro_rules! failed {
            ($class:ident, $stage:literal, $kind:literal, $error:expr, $ ($fields:tt)*) => {{
                if !strict_receipt {
                    tracing::warn!(operation_id, component = "welink_forwarding", peer = "GreeneTrans", stage = $stage, outcome = $kind, elapsed_ms = logging::elapsed_ms(started), $ ($fields)* "welink_transfer_result");
                }
                return Err(ClipboardFailure::$class($error.to_string()));
            }};
        }
        let zip = match verified_local_file(zip) {
            Ok(path) => path,
            Err(error) => failed!(
                NotStarted,
                "prepare",
                "path_error",
                "GreeneTrans 待发包路径不可用",
                os_code = error.raw_os_error(),
            ),
        };
        let Some(filename) = zip.file_name().and_then(OsStr::to_str) else {
            failed!(
                NotStarted,
                "prepare",
                "filename_error",
                "GreeneTrans 待发包名称不可用",
            );
        };
        if matches!(kind, UploadKind::Clipboard) && filename != CLIPBOARD_ZIP {
            return Err(ClipboardFailure::NotStarted(clipboard::NAME_ERROR.into()));
        }
        let mut receipt = match UploadConfirmation::at_boundary(&self.log, filename, strict_receipt)
        {
            Ok(receipt) => receipt,
            Err(error) if strict_receipt && error.kind() == io::ErrorKind::InvalidData => {
                return Err(ClipboardFailure::NotStarted(
                    "无法确定 GreeneTrans 日志起点是否无其他在途上传".into(),
                ));
            }
            Err(error) => failed!(
                NotStarted,
                "snapshot_log",
                "log_error",
                LOG_ERROR,
                os_code = error.raw_os_error(),
            ),
        };
        let Some(batch_directory) = zip.parent() else {
            failed!(
                NotStarted,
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
            Err(error) if strict_receipt && error.kind() == io::ErrorKind::Interrupted => {
                return Err(ClipboardFailure::NotStarted("上传在启动前已停止".into()));
            }
            Err(error) => failed!(
                NotStarted,
                "spawn",
                "spawn_error",
                "无法启动 GreeneTrans，请检查受管理的客户端安装",
                os_code = error.raw_os_error(),
            ),
        };
        let pid = child.pid();
        if !strict_receipt {
            tracing::info!(
                operation_id,
                component = "welink_forwarding",
                peer = "GreeneTrans",
                stage = "spawn",
                outcome = "started",
                pid,
                "welink_transfer_progress"
            );
        }
        let process_deadline = Instant::now() + process_timeout;
        let status = loop {
            let remaining = process_deadline.saturating_duration_since(Instant::now());
            match child.wait_step(remaining.min(CONFIRM_POLL)) {
                Ok(ChildWait::Exited(Ok(status))) => break status,
                Ok(ChildWait::Exited(Err(error))) => failed!(
                    Unconfirmed,
                    "exit",
                    "wait_error",
                    "无法确认 GreeneTrans 上传工具的退出结果",
                    pid,
                    os_code = error.raw_os_error(),
                ),
                Ok(ChildWait::Running) if remaining.is_zero() => {
                    let cleanup_os_code = child.stop();
                    failed!(
                        Unconfirmed,
                        "exit",
                        "process_timeout",
                        if strict_receipt && cleanup_os_code.is_some() {
                            CHILD_CLEANUP_UNCONFIRMED
                        } else if strict_receipt {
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
                    if !strict_receipt {
                        receipt.observe_empty_log(&self.log);
                    }
                }
                Err(error) => {
                    let cleanup_os_code = child.stop();
                    failed!(
                        Unconfirmed,
                        "exit",
                        "wait_error",
                        if strict_receipt && cleanup_os_code.is_some() {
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
        if !status.success() {
            if strict_receipt {
                if let Ok(Some(Receipt::Rejected(code))) =
                    receipt.read_receipt(&self.log, Instant::now() + confirm_timeout)
                {
                    return Err(clipboard::rejected(code));
                }
            }
            failed!(
                Unconfirmed,
                "exit",
                "nonzero_exit",
                "GreeneTrans 上传工具失败，请检查客户端",
                pid,
                exit_code = status.code(),
            );
        }
        if !strict_receipt {
            tracing::info!(
                operation_id,
                component = "welink_forwarding",
                peer = "GreeneTrans",
                stage = "confirmation",
                outcome = "waiting",
                pid,
                exit_code = 0,
                "welink_transfer_progress"
            );
        }
        let deadline = Instant::now() + confirm_timeout;
        while Instant::now() < deadline {
            match receipt.read_receipt(&self.log, deadline) {
                Ok(Some(Receipt::Confirmed)) => {
                    if !strict_receipt {
                        tracing::info!(
                            operation_id,
                            component = "welink_forwarding",
                            peer = "GreeneTrans",
                            stage = "confirmation",
                            outcome = "confirmed",
                            ftp_code = 226,
                            pid,
                            elapsed_ms = logging::elapsed_ms(started),
                            "welink_transfer_result"
                        );
                    }
                    return Ok(());
                }
                Ok(Some(Receipt::Rejected(code))) => return Err(clipboard::rejected(code)),
                Ok(None) => thread::sleep(
                    CONFIRM_POLL.min(deadline.saturating_duration_since(Instant::now())),
                ),
                Err(error) if log_is_busy(&error) => {
                    thread::sleep(
                        CONFIRM_POLL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidData => failed!(
                    Unconfirmed,
                    "confirmation",
                    "log_generation_unverified",
                    if strict_receipt {
                        "无法将 GreeneTrans 新日志归属到本次上传"
                    } else {
                        "无法核实轮转后的 GreeneTrans 新日志，待发包已保留"
                    },
                    pid,
                ),
                Err(error) => failed!(
                    Unconfirmed,
                    "confirmation",
                    "log_error",
                    LOG_ERROR,
                    pid,
                    os_code = error.raw_os_error(),
                ),
            }
        }
        failed!(
            Unconfirmed,
            "confirmation",
            "confirmation_timeout",
            if strict_receipt {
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
    data_open: bool,
    terminal: Option<Receipt>,
}

impl ClipboardReceipt {
    fn scan(&mut self, line: &[u8], filename: &[u8]) -> io::Result<()> {
        if self.discard_prefix {
            self.discard_prefix = false;
            return Ok(());
        }
        let line = clipboard_protocol_record(line);
        if data_command().is_match(line) {
            // 允许既有客户端的时间/标签前缀，但一次只接受一条完整的目标 STOR。
            if self.transfer || line.strip_prefix(b"STOR ") != Some(filename) {
                return Err(unattributable_log());
            }
            self.transfer = true;
        } else if self.transfer {
            match line {
                b"226 Transfer complete." if self.terminal.is_none() && self.data_open => {
                    self.terminal = Some(Receipt::Confirmed);
                }
                [b'1', b'2', b'5', b' ', ..] | [b'1', b'5', b'0', b' ', ..]
                    if self.terminal.is_none() && !self.data_open =>
                {
                    self.data_open = true;
                }
                // These are direct STOR refusals only before a data connection.
                [b'5', b'5', n @ (b'0' | b'3'), b' ', ..]
                    if !self.data_open && self.terminal.is_none() =>
                {
                    self.terminal = Some(Receipt::Rejected(550 + u16::from(n - b'0')));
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
}

fn clipboard_protocol_record(line: &[u8]) -> &[u8] {
    let line = line.trim_ascii();
    let command = data_command()
        .find(line)
        .map_or(line.len(), |event| event.start());
    let reply = ftp_reply()
        .find(line)
        .map_or(line.len(), |event| event.start());
    // 取第一个协议字段，避免跳过前面的异常回执或其他数据命令。
    let start = command.min(reply);
    if start == line.len() {
        line
    } else {
        &line[start..]
    }
}

fn unattributable_log() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "无法核实本次 GreeneTrans 日志")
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

fn check_clipboard_boundary(log: &mut File, end: u64) -> io::Result<()> {
    if end == 0 {
        return Ok(());
    }
    // A concurrent upload already in STOR at the observation boundary can
    // emit a late 226 after our STOR. Reject a visible open data transaction.
    let mut tail = [0; 4 * 1024];
    let count = bounded_len(end, tail.len());
    let start = end - count as u64;
    log.seek(SeekFrom::Start(start))?;
    log.read_exact(&mut tail[..count])?;
    let mut lines = tail[..count].rsplit(|byte| *byte == b'\n').peekable();
    while let Some(line) = lines.next() {
        if start != 0 && lines.peek().is_none() {
            break; // unknown prefix at the bounded lookback
        }
        let line = clipboard_protocol_record(line);
        if data_command().is_match(line)
            || matches!(
                line,
                [b'1', b'2', b'5', b' ', ..] | [b'1', b'5', b'0', b' ', ..]
            )
        {
            return Err(unattributable_log());
        }
        if line == b"226 Transfer complete."
            || matches!(line, [b'4' | b'5', b'0'..=b'9', b'0'..=b'9', b' ', ..])
        {
            break;
        }
    }
    Ok(())
}

struct UploadConfirmation<'a> {
    started: std::time::SystemTime,
    identity: Option<LogIdentity>,
    boundary: [u8; LOG_BOUNDARY_BYTES],
    offset: u64,
    target: bool,
    clipboard: Option<ClipboardReceipt>,
    partial: Vec<u8>,
    buffer: Vec<u8>,
    filename: &'a [u8],
}

impl<'a> UploadConfirmation<'a> {
    #[cfg(test)]
    fn start(path: &Path, filename: &'a str) -> io::Result<Self> {
        Self::at_boundary(path, filename, false)
    }

    fn at_boundary(path: &Path, filename: &'a str, clipboard: bool) -> io::Result<Self> {
        let started = std::time::SystemTime::now();
        let (identity, boundary, offset) = match open_log(path, false)? {
            Some((mut log, metadata)) => {
                let offset = metadata.len();
                if clipboard {
                    check_clipboard_boundary(&mut log, offset)?;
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
            started,
            identity,
            boundary,
            offset,
            target: false,
            clipboard: clipboard.then(|| ClipboardReceipt {
                discard_prefix: offset != 0 && boundary.last() != Some(&b'\n'),
                ..ClipboardReceipt::default()
            }),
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
        self.target = false;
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
            .map(|receipt| receipt.is_some())
    }

    fn read_receipt(&mut self, path: &Path, deadline: Instant) -> io::Result<Option<Receipt>> {
        // Don't keep a read handle across the child invocation or between polls:
        // the managed client owns log writing and may need exclusive access.
        let Some((mut log, metadata)) = open_log(path, false)? else {
            return if self.clipboard.is_some() && self.identity.is_some() {
                Err(unattributable_log())
            } else {
                Ok(None)
            };
        };
        let identity = log_identity(&log)?;
        let end = metadata.len();
        let replaced = self.identity.is_some_and(|previous| identity != previous);
        if self.clipboard.is_some()
            && (replaced
                || end < self.offset
                || (self.identity.is_none() && metadata.created()? <= self.started))
        {
            return Err(unattributable_log());
        }
        if (replaced || self.offset != 0) && end == 0 {
            // 实际看到空日志才能从零重读，上一代的 STOR 不能关联到下一代的 226。
            self.reset_empty(identity);
        } else {
            let anchored =
                self.offset <= end && log_boundary(&mut log, self.offset)? == self.boundary;
            if !anchored || (replaced && (self.offset == 0 || metadata.created()? <= self.started))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "日志被替换或缩短，无法证明新增范围",
                ));
            }
            if replaced {
                // 仅从已观测的字节边界向后读。复制而来的 STOR 和半行不延续。
                self.partial.clear();
                self.target = false;
            }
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
                if self.clipboard.is_some() && self.partial.len() + part.len() > IO_BUFFER_BYTES {
                    return Err(unattributable_log());
                }
                if part.last() == Some(&b'\n') {
                    let line = if self.partial.is_empty() {
                        part
                    } else {
                        self.partial.extend_from_slice(part);
                        &self.partial
                    };
                    if let Some(clipboard) = &mut self.clipboard {
                        clipboard.scan(line, self.filename)?;
                    } else {
                        let (target, receipt) = scan_line(line, self.target, self.filename);
                        self.target = target;
                        if receipt {
                            return Ok(Some(Receipt::Confirmed));
                        }
                    }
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
        if let Some(clipboard) = &self.clipboard {
            return Ok(clipboard.terminal.filter(|_| self.partial.is_empty()));
        }
        Ok(scan_line(&self.partial, self.target, self.filename)
            .1
            .then_some(Receipt::Confirmed))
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

fn scan_line(line: &[u8], mut target: bool, filename: &[u8]) -> (bool, bool) {
    static FAILED: LazyLock<BytesRegex> =
        LazyLock::new(|| regex_literal(BytesRegex::new(r"(?-u)\b[45]\d\d[ -]")));
    const RECEIPT: &[u8] = b"226 Transfer complete.";
    if let Some(command) = data_command().captures(line) {
        target = &command[1] == b"STOR"
            && command
                .get(2)
                .is_some_and(|entry| entry.as_bytes() == filename);
    }
    target &= !FAILED.is_match(line);
    (
        target,
        target && line.windows(RECEIPT.len()).any(|part| part == RECEIPT),
    )
}

#[cfg(test)]
#[path = "transfer/tests.rs"]
mod tests;
