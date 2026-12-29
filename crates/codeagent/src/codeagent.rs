//! CA-02～CA-08：统一凭据维护；SQLite 仅保存去敏状态。
use crate::service_exit::{Intake, Task};
use jchtools_foundation::app_exit;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{FileExt as _, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fs2::FileExt;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{LocalFree, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::Security::Cryptography::{
    CryptStringToBinaryW, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    CRYPT_STRING_BASE64,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};

const VALUE_NAME: &str = "JCH_CODEAGENT3_X_AUTH_TOKEN";
const PERIOD: Duration = Duration::from_secs(30 * 60);
const SERVICE_LOCK: &str = "codeagent-service.lock";
const CONTROL_LOCK: &str = "codeagent-service-control.lock";
const SYNC_QUEUED: u8 = 0;
const SYNC_ACCEPTED: u8 = 1;
// 2 是旧版不包含结果的回执，不能当作同步成功。
const SYNC_RESULTS_START: u8 = 3;
const SYNC_ID_BYTES: usize = 80;
const SYNC_DETAIL_OFFSET: u64 = 1 + SYNC_ID_BYTES as u64;
const SYNC_RESULTS: [CheckResult; 8] = [
    CheckResult::Updated,
    CheckResult::Unchanged,
    CheckResult::ReadFailed,
    CheckResult::DecodeFailed,
    CheckResult::DecryptFailed,
    CheckResult::InvalidUtf8,
    CheckResult::RegistryFailed,
    CheckResult::TestFailed,
];
type Result<T, E = String> = std::result::Result<T, E>;

/// 安全结果分类，详情不得传递凭据解析器错误正文。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum CheckResult {
    #[default]
    Waiting,
    Updated,
    Unchanged,
    ReadFailed,
    DecodeFailed,
    DecryptFailed,
    InvalidUtf8,
    RegistryFailed,
    TestFailed,
}
impl CheckResult {
    pub fn text(self) -> &'static str {
        match self {
            Self::TestFailed => "业务测试失败，未同步凭证",
            Self::Waiting => "等待首次检查",
            Self::Updated => "已更新注册表 Token",
            Self::Unchanged => "Token 未变化，无需写入",
            Self::ReadFailed => "读取凭据失败；保留已有 Token",
            Self::DecodeFailed => "凭据格式或 Base64 无效；保留已有 Token",
            Self::DecryptFailed => "CurrentUser DPAPI 解密失败；保留已有 Token",
            Self::InvalidUtf8 => "解密结果不是有效 UTF-8；保留已有 Token",
            Self::RegistryFailed => "注册表访问失败；保留已有 Token",
        }
    }
    pub fn failed(self) -> bool {
        !matches!(self, Self::Waiting | Self::Updated | Self::Unchanged)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Status {
    pub running: bool,
    pub pid: Option<u32>,
    pub interval_seconds: u64,
    pub last_check: Option<String>,
    pub result: CheckResult,
    #[serde(default)]
    pub detail: Option<String>,
}

fn open_db(root: &Path) -> Result<rusqlite::Connection> {
    jchtools_foundation::xberg_settings::open(root)
        .map_err(|_| "CodeAgent 配置数据库不可用".into())
}

// CA-05：后台存储操作不等待 SQLite 争用，凭据检查不依赖存储即时可用。
fn service_db(root: &Path) -> Result<rusqlite::Connection> {
    jchtools_foundation::xberg_settings::open_with_timeout(root, Duration::ZERO)
        .map_err(|_| "CodeAgent 配置数据库不可用".into())
}

fn open_lock_file(root: &Path, name: &str) -> Result<File> {
    std::fs::create_dir_all(root).map_err(|error| {
        tracing::error!(event = "codeagent_lock_failed", stage = "create_state_directory", path = %root.display(), error_type = ?error.kind(), error_code = error.raw_os_error(), "无法创建 CodeAgent 状态目录");
        "创建 CodeAgent 状态目录失败"
    })?;
    let path = root.join(name);
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|error| {
            tracing::error!(event = "codeagent_lock_failed", stage = "open_lock_file", path = %path.display(), error_type = ?error.kind(), error_code = error.raw_os_error(), "无法打开 CodeAgent 锁文件");
            "打开 CodeAgent 单实例锁失败".into()
        })
}

fn is_lock_contended(error: &std::io::Error) -> bool {
    // Windows 的 LockFileEx 返回 ERROR_LOCK_VIOLATION；不假设它映射为 WouldBlock。
    error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// 尝试对锁文件取得独占锁：争用属预期情形，按传入事件记录后返回 Ok(None)；
/// 其他失败返回 Err；取得成功返回 Ok(Some(file))，锁的持有期由调用方决定。
fn try_acquire_lock(
    file: File,
    contended_event: &'static str,
    contended_message: &str,
    failure_message: &'static str,
) -> Result<Option<File>> {
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if is_lock_contended(&error) => {
            tracing::info!(
                component = "codeagent",
                event = contended_event,
                "{}",
                contended_message
            );
            Ok(None)
        }
        Err(error) => {
            tracing::error!(event = "codeagent_lock_failed", stage = "acquire_lock", error_type = ?error.kind(), error_code = error.raw_os_error(), reason = failure_message, "无法取得 CodeAgent 锁");
            Err(failure_message.into())
        }
    }
}

fn running_at(root: &Path) -> Result<bool> {
    service_running(&mut open_lock_file(root, SERVICE_LOCK)?)
}

fn service_running(lock: &mut impl Read) -> Result<bool> {
    // Windows ReadFile 遇到后台独占锁会失败（空文件亦如此），但读取本身不持锁。
    match lock.read(&mut [0]) {
        Ok(_) => Ok(false),
        Err(error) if is_lock_contended(&error) => Ok(true),
        Err(error) => {
            tracing::error!(event = "codeagent_lock_failed", stage = "read_service_lock", error_type = ?error.kind(), error_code = error.raw_os_error(), "无法判断 CodeAgent 后台是否运行");
            Err("读取 CodeAgent 后台运行状态失败".into())
        }
    }
}

// CA-08：启动清理旧请求与维护请求串行，避免请求在启动握手中丢失。
fn control_lock(root: &Path) -> Result<File> {
    let lock = open_lock_file(root, CONTROL_LOCK)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    acquire_control_lock(lock, || Instant::now() >= deadline, || {
        std::thread::sleep(Duration::from_millis(50));
    })
}

fn acquire_control_lock(
    lock: File,
    expired: impl Fn() -> bool,
    mut pause: impl FnMut(),
) -> Result<File> {
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => return Ok(lock),
            Err(error) if is_lock_contended(&error) && !expired() => {
                pause();
            }
            Err(error) => {
                tracing::error!(event = "codeagent_lock_failed", stage = "acquire_control_lock", contended = is_lock_contended(&error), timed_out = expired(), error_type = ?error.kind(), error_code = error.raw_os_error(), "无法取得 CodeAgent 维护锁");
                return Err("取得 CodeAgent 维护锁失败".into());
            }
        }
    }
}

fn remove_stop_request(root: &Path) -> Result<()> {
    match std::fs::remove_file(root.join("codeagent-service.stop")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("清理 CodeAgent 维护请求失败".into()),
    }
}

/// CA-08：只请求本应用后台自然退出，不依赖 SQLite，不终止任何进程。
/// 返回成功前等待持锁进程退出及单实例锁释放，安装器随后才可替换/删除镜像。
pub fn stop() -> Result<()> {
    stop_at(
        &jchtools_foundation::app_paths::state_dir()?,
        open_exit_wait,
        |running| {
            let deadline = Instant::now() + Duration::from_secs(15);
            wait_for_lock_release(running, || Instant::now() >= deadline, || {
                std::thread::sleep(Duration::from_millis(25));
            })
        },
    )
}

fn stop_at<W>(
    root: &Path,
    open_exit_wait: impl FnOnce(u32) -> Result<W>,
    wait_for_release: impl FnOnce(&mut dyn FnMut() -> Result<bool>) -> Result<()>,
) -> Result<()>
where
    W: FnOnce() -> Result<()>,
{
    let _control = control_lock(root)?;
    let mut running = || running_at(root);
    if !running()? {
        return remove_stop_request(root);
    }
    let wait_for_exit = open_exit_wait(read_service_pid(root)?)?;
    std::fs::write(root.join("codeagent-service.stop"), b"stop")
        .map_err(|_| "发送 CodeAgent 维护请求失败")?;
    wait_for_exit()?;
    wait_for_release(&mut running)?;
    remove_stop_request(root)
}

fn read_service_pid(root: &Path) -> Result<u32> {
    let path = root.join("codeagent-service.pid");
    let value = std::fs::read_to_string(&path).map_err(|error| {
        tracing::error!(event = "codeagent_pid_read_failed", path = %path.display(), error_type = ?error.kind(), error_code = error.raw_os_error(), "读取 CodeAgent 后台进程身份失败");
        "读取 CodeAgent 后台进程身份失败"
    })?;
    let Some(pid) = value.parse::<u32>().ok().filter(|pid| *pid != 0) else {
        tracing::error!(event = "codeagent_pid_invalid", path = %path.display(), "CodeAgent 后台进程身份无效");
        return Err("读取 CodeAgent 后台进程身份失败".into());
    };
    Ok(pid)
}

fn open_exit_wait(pid: u32) -> Result<impl FnOnce() -> Result<()>> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};

    // SAFETY: PID 由持锁的本应用实例发布；只申请同步权限，不修改或终止进程。
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    let process = if raw.is_null() {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: 本函数拥有 OpenProcess 返回的唯一有效句柄。
        Ok(unsafe { OwnedHandle::from_raw_handle(raw.cast()) })
    };
    process_exit_wait(
        process,
        move || app_exit::ControlEndpoint::Background.owns_pid(pid),
        |process| {
            // SAFETY: OwnedHandle 保证句柄在整个有界等待期间有效。
            unsafe { WaitForSingleObject(process.as_raw_handle().cast(), 15_000) }
        },
    )
}

fn process_exit_wait<P>(
    process: std::io::Result<P>,
    hosted: impl FnOnce() -> bool,
    wait: impl FnOnce(P) -> u32,
) -> Result<impl FnOnce() -> Result<()>> {
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};

    let process = match process {
        Ok(process) => Some(process),
        // 在读取 PID 后已经自然退出。
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER.cast_signed()) => None,
        Err(_) => return Err("打开 CodeAgent 后台退出等待句柄失败".into()),
    };
    Ok(move || {
        if process.filter(|_| !hosted()).is_some_and(|process| wait(process) != WAIT_OBJECT_0) {
            return Err("等待 CodeAgent 后台自然退出失败".into());
        }
        Ok(())
    })
}

fn wait_for_lock_release(
    mut running: impl FnMut() -> Result<bool>,
    expired: impl Fn() -> bool,
    mut pause: impl FnMut(),
) -> Result<()> {
    while running()? {
        if expired() {
            return Err("CodeAgent 后台单实例锁尚未释放".into());
        }
        pause();
    }
    Ok(())
}

pub fn status() -> Result<Status> {
    let root = jchtools_foundation::app_paths::state_dir()?;
    read_status(&open_db(&root)?, &root)
}

fn read_status(connection: &rusqlite::Connection, root: &Path) -> Result<Status> {
    let mut state = read_record(connection)?;
    state.interval_seconds = PERIOD.as_secs();
    state.running = running_at(root)?;
    state.pid = None;
    // 不抢先占用启动所需的维护锁。登记期间保留运行标志，但不把历史 PID 当作就绪依据。
    if !state.running {
        return Ok(state);
    }
    if let Some(_control) = try_acquire_lock(
        open_lock_file(root, CONTROL_LOCK)?,
        "codeagent_identity_pending",
        "CodeAgent 正在启动或维护，暂不返回进程身份",
        "读取 CodeAgent 进程身份时取得维护锁失败",
    )? {
        state.running = running_at(root)?;
        if state.running {
            state.pid = Some(read_service_pid(root)?);
        }
    }
    Ok(state)
}

fn read_record(connection: &rusqlite::Connection) -> Result<Status> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='codeagent_status'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| "读取 CodeAgent 状态失败")?;
    value.map_or_else(
        || Ok(Status::default()),
        |value| serde_json::from_str(&value).map_err(|_| "CodeAgent 状态记录无效".into()),
    )
}
fn publish(root: &Path, state: &Status) -> Result<()> {
    publish_to(&service_db(root)?, state)
}

fn publish_to(connection: &rusqlite::Connection, state: &Status) -> Result<()> {
    let value = serde_json::to_string(state).map_err(|_| "编码 CodeAgent 状态失败")?;
    connection.execute(
        "INSERT INTO app_settings(key,value) VALUES('codeagent_status',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [value],
    ).map_err(|error| match error.sqlite_error_code() {
        Some(code) => format!("保存 CodeAgent 状态失败：{code:?}"),
        None => "保存 CodeAgent 状态失败".into(),
    })?;
    Ok(())
}

/// CA-05：调用方只启动并观察，不拥有服务；单实例的最终裁决在服务持有的文件锁。
pub fn ensure_started() -> Result<Status> {
    ensure_started_with_host(|| Ok(()))
}

pub fn ensure_started_with_host(start_host: impl FnOnce() -> Result<()>) -> Result<Status> {
    ensure_started_at(
        &jchtools_foundation::app_paths::state_dir()?,
        || start_host().and_then(|()| activate_background()),
        pause_status_poll,
    )
}

fn activate_background() -> Result<()> {
    app_exit::ControlEndpoint::Background.activate("codeagent").map(drop)
}

fn pause_status_poll() {
    std::thread::sleep(Duration::from_millis(50));
}

fn ensure_started_at(
    root: &Path,
    activate: impl FnOnce() -> Result<()>,
    pause: impl FnMut(),
) -> Result<Status> {
    ensure_started_with(
        || running_at(root),
        activate,
        || {
            let deadline = Instant::now() + Duration::from_secs(5);
            wait_until_service_ready(
                || read_status(&open_db(root)?, root),
                || Instant::now() < deadline,
                pause,
            )
        },
    )
}

fn ensure_started_with(
    running: impl FnOnce() -> Result<bool>,
    activate: impl FnOnce() -> Result<()>,
    wait: impl FnOnce() -> Result<Status>,
) -> Result<Status> {
    if !running()? {
        activate()?;
    }
    wait()
}

fn wait_until_service_ready(
    mut status: impl FnMut() -> Result<Status>,
    mut time_left: impl FnMut() -> bool,
    mut pause: impl FnMut(),
) -> Result<Status> {
    while time_left() {
        let current = status()?;
        if current.running && current.pid.is_some() {
            return Ok(current);
        }
        pause();
    }
    Err("CodeAgent 后台尚未就绪，请稍后重试".into())
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn locations() -> Result<(PathBuf, String)> {
    locations_for(jchtools_foundation::logging::environment_var("USERPROFILE"))
}

fn locations_for(profile: Option<std::ffi::OsString>) -> Result<(PathBuf, String)> {
    let profile = profile.ok_or("无法定位当前用户凭据目录")?;
    Ok((
        PathBuf::from(profile)
            .join(".cac")
            .join(".credentials.json"),
        "Environment".into(),
    ))
}

fn decode_base64(value: &str) -> std::result::Result<Vec<u8>, CheckResult> {
    let encoded = wide(value);
    let count = u32::try_from(encoded.len() - 1).map_err(|_| CheckResult::DecodeFailed)?;
    let mut size = 0;
    // SAFETY: 输入及长度对应有效 UTF-16 缓冲区；第一次只查询所需大小。
    if unsafe {
        CryptStringToBinaryW(
            encoded.as_ptr(),
            count,
            CRYPT_STRING_BASE64,
            std::ptr::null_mut(),
            &raw mut size,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
        || size == 0
    {
        return Err(CheckResult::DecodeFailed);
    }
    let mut decoded = vec![0; size as usize];
    // SAFETY: 输出缓冲区按 API 查询结果分配，size 提供真实容量。
    if unsafe {
        CryptStringToBinaryW(
            encoded.as_ptr(),
            count,
            CRYPT_STRING_BASE64,
            decoded.as_mut_ptr(),
            &raw mut size,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(CheckResult::DecodeFailed);
    }
    decoded.truncate(size as usize);
    Ok(decoded)
}

/// CA-02：只使用 CurrentUser、NULL 熵及禁止交互的 DPAPI，错误不含密文或明文。
pub fn decrypt_token(ciphertext: &[u8]) -> std::result::Result<String, CheckResult> {
    decrypt_token_with(ciphertext, dpapi_unprotect).map_err(|error| error.result)
}

fn decrypt_token_with(
    ciphertext: &[u8],
    unprotect: impl Fn(&[u8]) -> io::Result<Vec<u8>>,
) -> Result<String, Failure> {
    let bytes = unprotect(ciphertext).map_err(|error| {
        Failure::sync(CheckResult::DecryptFailed, format_args!("当前用户 DPAPI 解密失败：{error}"))
    })?;
    String::from_utf8(bytes).map_err(|_| Failure::sync(CheckResult::InvalidUtf8, "解密结果不是有效 UTF-8"))
}

fn dpapi_unprotect(ciphertext: &[u8]) -> io::Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(ciphertext.len()).map_err(|_| io::ErrorKind::InvalidInput)?,
        pbData: ciphertext.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: 输入在调用期间有效；DPAPI 分配输出，稍后由 LocalFree 释放。
    if unsafe {
        CryptUnprotectData(
            &raw const input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut output,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if output.pbData.is_null() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY: DPAPI 输出是 cbData 字节的有效分配；复制后清除本机明文缓冲区并只释放一次。
    let bytes = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let plaintext = bytes.to_vec();
    for byte in bytes {
        // SAFETY: byte 是上述有效输出缓冲区中独占借用的可写字节。
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    // SAFETY: 该指针由 DPAPI 分配，已停止访问且只释放一次。
    unsafe { LocalFree(output.pbData.cast()) };
    Ok(plaintext)
}

/// 测试替身：仅合成标记加明文，不调用真实 DPAPI、不接触任何真实账户。
#[cfg(test)]
const FAKE_PROTECT_PREFIX: &[u8] = b"\0fake-dpapi\0";

/// 测试替身的“保护”：给合成明文加上固定标记。
#[cfg(test)]
pub(crate) fn fake_protect(plaintext: &[u8]) -> Vec<u8> {
    [FAKE_PROTECT_PREFIX, plaintext].concat()
}

/// 测试替身的“解保护”：缺少标记即解密失败，与真实 DPAPI 的失败分类一致。
#[cfg(test)]
fn fake_unprotect(ciphertext: &[u8]) -> io::Result<Vec<u8>> {
    ciphertext
        .strip_prefix(FAKE_PROTECT_PREFIX)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| io::Error::from_raw_os_error(13))
}

/// 测试替身的完整解密：与生产共用 UTF-8 分类逻辑。
#[cfg(test)]
pub(crate) fn fake_decrypt_token(ciphertext: &[u8]) -> std::result::Result<String, CheckResult> {
    decrypt_token_with(ciphertext, fake_unprotect).map_err(|failure| failure.result)
}

struct RegistryKey(HKEY);
impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: 句柄由 RegCreateKeyExW 成功打开或创建且只关闭一次。
        unsafe { RegCloseKey(self.0) };
    }
}

trait RegistryValue {
    fn query(&self, kind: &mut u32, size: &mut u32, value: Option<&mut [u16]>) -> u32;
    fn set(&self, value: &[u16], size: u32) -> u32;
}

struct WinRegistryValue {
    key: RegistryKey,
    name: Vec<u16>,
}

impl WinRegistryValue {
    fn open(subkey: &str) -> Result<Self, u32> {
        let subkey = wide(subkey);
        let mut raw = std::ptr::null_mut();
        // SAFETY: 仅打开或创建当前用户目标键，生产路径固定为 Environment。
        let code = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                std::ptr::null(),
                &raw mut raw,
                std::ptr::null_mut(),
            )
        };
        if code != ERROR_SUCCESS {
            return Err(code);
        }
        Ok(Self {
            key: RegistryKey(raw),
            name: wide(VALUE_NAME),
        })
    }
}

impl RegistryValue for WinRegistryValue {
    fn query(&self, kind: &mut u32, size: &mut u32, value: Option<&mut [u16]>) -> u32 {
        // SAFETY: 名称以 NUL 结尾；输出缓冲区为空或按前一次查询的大小分配。
        unsafe {
            RegQueryValueExW(
                self.key.0,
                self.name.as_ptr(),
                std::ptr::null(),
                kind,
                value.map_or(std::ptr::null_mut(), |value| value.as_mut_ptr().cast()),
                size,
            )
        }
    }

    fn set(&self, value: &[u16], size: u32) -> u32 {
        // SAFETY: UTF-16 REG_SZ 包含终止 NUL，size 为真实字节数。
        unsafe {
            RegSetValueExW(
                self.key.0,
                self.name.as_ptr(),
                0,
                REG_SZ,
                value.as_ptr().cast(),
                size,
            )
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Failure {
    result: CheckResult,
    detail: String,
}

type Outcome = Result<CheckResult, Failure>;

impl Failure {
    fn sync(result: CheckResult, reason: impl std::fmt::Display) -> Self {
        Self { result, detail: format!("业务测试成功，凭证同步失败：{reason}") }
    }

    fn registry(stage: &str, code: u32) -> Self {
        Self::sync(CheckResult::RegistryFailed, format_args!("{stage} HKCU\\Environment\\{VALUE_NAME} 失败（Windows 错误码 {code}）"))
    }
}

fn update_registry(subkey: &str, token: &str) -> Outcome {
    update_registry_with(subkey, token, WinRegistryValue::open)
}

fn update_registry_with<V: RegistryValue>(
    subkey: &str,
    token: &str,
    open: impl FnOnce(&str) -> Result<V, u32>,
) -> Outcome {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    tracing::debug!(event = "codeagent_registry_update_requested", %operation_id, key = %subkey, value_name = VALUE_NAME, "请求更新注册表凭据");
    let span = jchtools_foundation::logging::operation_span_with_id(
        "codeagent",
        "registry_update",
        &operation_id,
    );
    let _entered = span.enter();
    let started = Instant::now();
    let result = (|| {
        if token.is_empty() || token.contains('\0') {
            return Err(Failure::sync(CheckResult::RegistryFailed, "解密后的凭证为空或含有空字符，未写入注册表"));
        }
        let value = wide(token);
        let key = open(subkey);
        let code = key.as_ref().err().copied().unwrap_or(ERROR_SUCCESS);
        tracing::debug!(
            event = "codeagent_registry_stage",
            stage = "create_or_open",
            error_code = code,
            view = "default",
            value_name = VALUE_NAME,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "注册表操作完成"
        );
        let key = key.map_err(|code| Failure::registry("打开", code))?;
        let mut kind = 0;
        let mut size = 0;
        let queried = key.query(&mut kind, &mut size, None);
        tracing::debug!(
            event = "codeagent_registry_stage",
            stage = "query_size",
            error_code = queried,
            registry_type = kind,
            size,
            view = "default",
            elapsed_ms = started.elapsed().as_millis() as u64,
            "注册表操作完成"
        );
        if queried != ERROR_SUCCESS && queried != ERROR_FILE_NOT_FOUND {
            return Err(Failure::registry("查询长度", queried));
        }
        if queried == ERROR_SUCCESS && kind == REG_SZ && size as usize == value.len() * 2 {
            let mut current = vec![0u16; value.len()];
            let code = key.query(&mut kind, &mut size, Some(&mut current));
            tracing::debug!(
                event = "codeagent_registry_stage",
                stage = "query_value",
                error_code = code,
                registry_type = kind,
                size,
                view = "default",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "注册表操作完成"
            );
            if code != ERROR_SUCCESS {
                return Err(Failure::registry("读取", code));
            }
            if kind == REG_SZ && current == value {
                return Ok(CheckResult::Unchanged);
            }
        }
        let size = u32::try_from(value.len() * 2).map_err(|_| Failure::sync(CheckResult::RegistryFailed, "凭证长度超出注册表限制"))?;
        let code = key.set(&value, size);
        tracing::debug!(
            event = "codeagent_registry_stage",
            stage = "set_value",
            error_code = code,
            registry_type = REG_SZ,
            size,
            view = "default",
            elapsed_ms = started.elapsed().as_millis() as u64,
            "注册表操作完成"
        );
        if code != ERROR_SUCCESS {
            return Err(Failure::registry("写入", code));
        }
        Ok(CheckResult::Updated)
    })();
    match &result {
        Ok(outcome) => {
            tracing::info!(event = "codeagent_registry_update_completed", %operation_id, key = %subkey, result = ?outcome, "注册表凭据更新完成")
        }
        Err(outcome) => {
            tracing::warn!(event = "codeagent_registry_update_failed", %operation_id, key = %subkey, result = ?outcome, "注册表凭据更新失败")
        }
    }
    result
}

// CA-04：只有固定命令成功后才允许读取文件和更新注册表。
fn refresh_credentials(
    test: impl FnOnce() -> Result<()>,
    sync: impl FnOnce() -> Outcome,
) -> Outcome {
    tracing::info!(event = "codeagent_refresh_started", "开始 CodeAgent 业务测试");
    let outcome = test().map_err(|reason| Failure {
        result: CheckResult::TestFailed,
        detail: format!("业务测试失败：codeagent -p hello：{reason}；未同步凭证"),
    }).and_then(|()| sync());
    match &outcome {
        Err(failure) => tracing::warn!(event = "codeagent_refresh_failed", ?failure, "凭据刷新失败"),
        Ok(result) => tracing::info!(event = "codeagent_refresh_completed", ?result, "凭据刷新完成"),
    }
    outcome
}

#[cfg(test)]
mod tests;

/// 由 GUI 工作线程请求一次测试和同步，并等待后台发布检查结果。
pub fn sync_local_now(start_host: impl FnOnce() -> Result<()>) -> Result<()> {
    sync_local_now_with(
        app_exit::paused(),
        jchtools_foundation::app_paths::state_dir,
        || start_host().and_then(|()| activate_background()),
        pause_status_poll,
    )
}

fn sync_local_now_with(
    paused: bool,
    root: impl FnOnce() -> Result<PathBuf>,
    activate: impl FnOnce() -> Result<()>,
    mut pause: impl FnMut(),
) -> Result<()> {
    if paused {
        return Err("应用正在退出，暂不受理 CodeAgent 凭据同步".into());
    }
    use jchtools_foundation::logging::{new_operation_id, operation_span_with_id};
    let request_id = new_operation_id();
    let span = operation_span_with_id("codeagent", "manual_sync", &request_id);
    let _entered = span.enter();
    let root = root()?;
    if !running_at(&root)? {
        activate()?;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let (pid, path, request) = loop {
        // 后台须先取得维护锁才能启动。观察到实例后再等登记完成，并在锁内复核。
        if running_at(&root)? {
            let _control = acquire_control_lock(
                open_lock_file(&root, CONTROL_LOCK)?,
                || Instant::now() >= deadline,
                &mut pause,
            )?;
            if running_at(&root)? {
                let pid = read_service_pid(&root)?;
                let path = sync_request_path(&root, pid);
                let request = submit_sync_request(&path, &request_id)?;
                tracing::info!(event = "codeagent_manual_sync_requested", %request_id, peer_pid = pid, path = %path.display(), "已提交本地凭据检查请求");
                break (pid, path, request);
            }
        }
        if Instant::now() >= deadline {
            return Err("CodeAgent 后台尚未就绪，请稍后重试".into());
        }
        pause();
    };
    let deadline = Instant::now() + Duration::from_secs(75);
    let result = wait_for_sync(
        request,
        || Ok(running_at(&root)? && read_service_pid(&root)? == pid),
        || Instant::now() < deadline,
        pause,
    );
    match &result {
        Ok(()) => tracing::info!(event = "codeagent_manual_sync_published", %request_id, peer_pid = pid, path = %path.display(), "收到本次凭据检查的成功回执"),
        Err(error) => tracing::warn!(event = "codeagent_manual_sync_wait_failed", %request_id, peer_pid = pid, path = %path.display(), %error, "本次凭据检查未确认成功，不自动重试"),
    }
    result
}

fn sync_request_path(root: &Path, pid: u32) -> PathBuf {
    // 新后台不接管旧后台未完成的手动请求。
    root.join(format!("codeagent-service-{pid}.sync-request"))
}

fn submit_sync_request(request: &Path, request_id: &str) -> Result<File> {
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

    // 请求由调用方的句柄拥有。成功、超时或进程退出均释放请求，后台只在本轮持有同一文件。
    let mut metadata = [0; SYNC_ID_BYTES];
    metadata[..request_id.len()].copy_from_slice(request_id.as_bytes());
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(request)
        .and_then(|file| {
            if file.seek_write(&metadata, 1)? != metadata.len() {
                return Err(io::ErrorKind::WriteZero.into());
            }
            Ok(file)
        })
        .map_err(|error| {
            tracing::warn!(event = "codeagent_manual_sync_request_failed", %request_id, path = %request.display(), error_code = error.raw_os_error(), "发送本地凭据检查请求失败");
            if error.kind() == io::ErrorKind::AlreadyExists {
                "CodeAgent 凭据同步正在进行".into()
            } else {
                "发送 CodeAgent 凭据同步请求失败".into()
            }
        })
}

fn sync_progress(request: &File) -> io::Result<u8> {
    let mut byte = [SYNC_QUEUED];
    request.seek_read(&mut byte, 0)?;
    Ok(byte[0])
}

fn mark_sync_progress(request: &File, progress: u8) -> bool {
    match request.seek_write(&[progress], 0) {
        Ok(1) => true,
        result => {
            tracing::warn!(event = "codeagent_manual_sync_ack_failed", ?result, "回报本地凭据检查进度失败");
            false
        }
    }
}

fn pending_sync(path: &Path) -> Option<(File, u8, String)> {
    let request = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .and_then(|file| {
            let mut metadata = [0; SYNC_ID_BYTES];
            if file.seek_read(&mut metadata, 1)? != metadata.len() {
                // 文件刚创建，提交者尚未写入标识。
                return Ok(None);
            }
            let end = metadata.iter().position(|&byte| byte == 0).unwrap_or(metadata.len());
            let id = &metadata[..end];
            if id.is_empty() || !id.iter().all(|byte| byte.is_ascii_digit() || *byte == b'-') {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let id = str::from_utf8(id).map_err(|_| io::ErrorKind::InvalidData)?.to_owned();
            sync_progress(&file).map(|progress| Some((file, progress, id)))
        });
    match request {
        Ok(request) => request,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(event = "codeagent_manual_sync_read_failed", path = %path.display(), error_code = error.raw_os_error(), "读取本地凭据检查请求失败");
            None
        }
    }
}

fn wait_for_sync(
    request: File,
    mut running: impl FnMut() -> Result<bool>,
    mut time_left: impl FnMut() -> bool,
    mut pause: impl FnMut(),
) -> Result<()> {
    while time_left() {
        match sync_progress(&request).map_err(|_| "读取 CodeAgent 同步回执失败，结果未确认")? {
            SYNC_QUEUED | SYNC_ACCEPTED => (),
            receipt => {
                let result = receipt.checked_sub(SYNC_RESULTS_START)
                    .and_then(|index| SYNC_RESULTS.get(usize::from(index)))
                    .ok_or("CodeAgent 同步回执无有效结果，未确认凭据同步")?;
                if !result.failed() {
                    return Ok(());
                }
                let mut detail = String::new();
                let mut payload = &request;
                use std::io::{Seek, SeekFrom};
                payload.seek(SeekFrom::Start(SYNC_DETAIL_OFFSET)).and_then(|_| payload.read_to_string(&mut detail))
                    .map_err(|_| "无法读取本次凭证刷新错误详情")?;
                return Err(if detail.is_empty() { result.text().into() } else { detail });
            }
        }
        match running() {
            Ok(true) => pause(),
            Ok(false) => return Err("CodeAgent 后台已停止，未确认凭据同步结果".into()),
            Err(error) => return Err(format!("未确认凭据同步结果：{error}")),
        }
    }
    Err("等待 CodeAgent 凭据同步结果超时，结果未确认".into())
}

#[cfg(not(test))]
pub(crate) fn read_token() -> Result<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_SZ};
    let (_, registry) = locations()?;
    let subkey = wide(&registry);
    let name = wide(VALUE_NAME);
    read_registry_token(&registry, |value, size| {
        // SAFETY: 名称以 NUL 结束，空缓冲区仅查询大小；非空时按上次返回的字节数分配。
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                value.map_or(std::ptr::null_mut(), |value| value.as_mut_ptr().cast()),
                size,
            )
        }
    })
}

fn read_registry_token(
    registry: &str,
    mut query: impl FnMut(Option<&mut [u16]>, &mut u32) -> u32,
) -> Result<String> {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    tracing::debug!(event = "codeagent_registry_read_requested", %operation_id, key = %registry, value_name = VALUE_NAME, "请求读取注册表凭据");
    let mut size = 0;
    let code = query(None, &mut size);
    if code != ERROR_SUCCESS || !(4..=65_536).contains(&size) || !size.is_multiple_of(2) {
        tracing::warn!(event = "codeagent_registry_read_failed", %operation_id, stage = "size", error_code = code, size, "读取注册表凭据失败");
        return Err("本机凭据不可用".into());
    }
    let mut value = vec![0u16; size as usize / 2];
    let code = query(Some(&mut value), &mut size);
    if code != ERROR_SUCCESS || size <= 2 || !size.is_multiple_of(2) {
        tracing::warn!(event = "codeagent_registry_read_failed", %operation_id, stage = "value", error_code = code, size, "读取注册表凭据失败");
        return Err("本机凭据不可用".into());
    }
    let result =
        String::from_utf16(&value[..size as usize / 2 - 1]).map_err(|_| "本机凭据格式无效".into());
    tracing::debug!(event = "codeagent_registry_read_completed", %operation_id, success = result.is_ok(), size, "注册表凭据读取结束");
    result
}

fn synchronize(
    read: impl FnOnce(&Path) -> std::io::Result<Vec<u8>>,
    unprotect: impl Fn(&[u8]) -> io::Result<Vec<u8>>,
    locations: Result<(PathBuf, String)>,
update: impl FnOnce(&str, &str) -> Outcome,
) -> Outcome {
    let (source, registry) = locations.map_err(|reason| Failure::sync(CheckResult::ReadFailed, reason))?;
    let started = Instant::now();
    tracing::debug!(event = "codeagent_source_read_requested", path = %source.display(), "读取凭据来源文件");
    let bytes = read(&source).map_err(|error| {
        tracing::warn!(event = "codeagent_source_read_failed", path = %source.display(), error_kind = ?error.kind(), error_code = ?error.raw_os_error(), elapsed_ms = started.elapsed().as_millis() as u64, "读取凭据来源文件失败");
        let reason = error.raw_os_error().map_or_else(|| error.kind().to_string(), |code| io::Error::from_raw_os_error(code).to_string());
        Failure::sync(CheckResult::ReadFailed, format_args!("无法读取 {}：{reason}", source.display()))
    })?;
    tracing::debug!(event = "codeagent_source_read_completed", path = %source.display(), bytes = bytes.len(), elapsed_ms = started.elapsed().as_millis() as u64, "凭据来源文件读取完成");
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        Failure::sync(CheckResult::DecodeFailed, format_args!("凭据文件 JSON 无效（第 {} 行，第 {} 列）", error.line(), error.column()))
    })?;
    let encoded = value.get("idaasOAuth").and_then(|oauth| oauth.get("xAuthToken"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| Failure::sync(CheckResult::DecodeFailed, "凭据文件缺少 idaasOAuth.xAuthToken 字符串"))?;
    let decrypt_started = Instant::now();
    tracing::debug!(event = "codeagent_decrypt_requested", path = %source.display(), "开始解码和解密凭据");
    let bytes = decode_base64(encoded).map_err(|result| Failure::sync(result, "xAuthToken 为空或 Base64 编码无效"))?;
    let token = decrypt_token_with(&bytes, unprotect)?;
    tracing::debug!(event = "codeagent_decrypt_completed", path = %source.display(), elapsed_ms = decrypt_started.elapsed().as_millis() as u64, "凭据解密完成");
    update(&registry, &token)
}

fn prepare_service(root: &Path, pid: u32) -> Result<Option<(File, File)>> {
    let control = open_lock_file(root, CONTROL_LOCK)?;
    let Some(control) = try_acquire_lock(
        control,
        "codeagent_service_maintenance_active",
        "CodeAgent 正在维护，后台不启动",
        "取得 CodeAgent 维护锁失败",
    )? else {
        return Ok(None);
    };
    let lock = open_lock_file(root, SERVICE_LOCK)?;
    let Some(lock) = try_acquire_lock(
        lock,
        "codeagent_service_already_running",
        "CodeAgent 后台已在运行",
        "取得 CodeAgent 后台单实例锁失败",
    )? else {
        return Ok(None);
    };
    remove_stop_request(root)?;
    let path = root.join("codeagent-service.pid");
    std::fs::write(&path, pid.to_string()).map_err(|error| {
        tracing::error!(event = "codeagent_pid_publish_failed", pid, path = %path.display(), error_type = ?error.kind(), error_code = error.raw_os_error(), "发布 CodeAgent 后台进程身份失败");
        "发布 CodeAgent 后台进程身份失败"
    })?;
    tracing::info!(event = "codeagent_pid_published", pid, path = %path.display(), "已登记 CodeAgent 后台进程身份");
    Ok(Some((control, lock)))
}

/// CA-04 / CA-05：后台拥有锁到退出，GUI 生命周期与本循环无关；维护期间不等待重启。
pub fn serve() -> Result<()> {
    // 锁保持到服务进程真正结束（包括 main 的日志刷盘），不在 serve 返回时提前释放。
    static PROCESS_LOCK: std::sync::OnceLock<File> = std::sync::OnceLock::new();
    use jchtools_foundation::app_paths::{self, Group};
    let root = app_paths::state_dir()?;
    let settings = app_paths::group_dir(&root, Group::Config);
    let sharing = app_paths::group_dir(&root, Group::CodeAgentSharing);
    if let Err(error) = settings {
        tracing::warn!(event = "codeagent_settings_unavailable", %error, "无法选择配置存储");
    }
    serve_at(
        &root,
        std::process::id(),
        || (!app_exit::hosting_modules()).then_some(&PROCESS_LOCK),
        |intake| app_exit::listen_named_module("CodeAgent 凭据维护与模型共享", move |phase| Ok(intake.phase(phase))),
        |_, intake| match sharing {
            Ok(directory) => Some(crate::sharing::start(directory, intake)),
            Err(error) => {
                tracing::error!(event = "sharing_unavailable", %error, "共享后台不可用，凭据维护继续");
                None
            }
        },
        |cancel| {
            let result = refresh_credentials(
                || jchtools_scheduled_tasks::refresh_codeagent(cancel),
                || synchronize(|source| std::fs::read(source), dpapi_unprotect, locations(), update_registry),
            );
            (result, chrono::Local::now().to_rfc3339())
        },
        || std::thread::sleep(Duration::from_secs(1)),
    )
}

fn serve_at<'a, L, S>(
    root: &Path,
    pid: u32,
    process_lock: impl FnOnce() -> Option<&'a std::sync::OnceLock<File>>,
    listen: impl FnOnce(Intake) -> Result<L>,
    start_sharing: impl FnOnce(&Path, Intake) -> S,
    mut check: impl FnMut(&dyn Fn() -> bool) -> (Outcome, String),
    mut pause: impl FnMut(),
) -> Result<()> {
    use jchtools_foundation::background_runtime::Status as RuntimeStatus;
    let Some((control, lock)) = prepare_service(root, pid)? else {
        publish_runtime(RuntimeStatus::Unknown, Some("当前用户的凭据维护已由其他会话持有"));
        return Ok(());
    };
    publish_runtime(RuntimeStatus::Starting, None);
    let stop_request = root.join("codeagent-service.stop");
    let sync_request = sync_request_path(root, pid);
    let hosted_lock = if let Some(process_lock) = process_lock() {
        process_lock
            .set(lock)
            .map_err(|_| "CodeAgent 后台进程锁已登记")?;
        None
    } else {
        Some(lock)
    };
    drop(control);
    let intake = Intake::default();
    let lifetime = listen(intake.clone())?;
    let _attached = jchtools_foundation::background_runtime::attach(
        jchtools_foundation::tool_catalog::CapabilityKey::CodeAgentToken,
    );
    let connection = service_db(root).ok();
    let publish_state = |state: &Status| publish(root, state);
    let mut service = ServicePoll::new(connection.as_ref(), pid, publish_state);
    tracing::info!(
        component = "codeagent",
        event = "codeagent_service_started",
        "CodeAgent 后台开始运行"
    );
    let sharing = start_sharing(root, intake.clone());
    let exiting = loop {
        if intake.stopping() {
            break true;
        }
        if stop_request.exists() {
            break false;
        }
        service.tick(
            &intake,
            &sync_request,
            Instant::now(),
            |cancel| check(&|| cancel() || stop_request.exists()),
            publish_state,
        );
        // 没有请求且未到期时不读取凭据或数据库。
        pause();
    };

    publish_runtime(RuntimeStatus::Stopping, None);
    drop(sharing);
    service.finish(publish_state);
    publish_runtime(RuntimeStatus::Pending, None);
    tracing::info!(
        component = "codeagent",
        event = "codeagent_service_stopped",
        app_exit = exiting,
        "CodeAgent 后台已停止"
    );
    drop(hosted_lock);
    drop(lifetime);
    Ok(())
}

fn publish_runtime(status: jchtools_foundation::background_runtime::Status, reason: Option<&'static str>) {
    jchtools_foundation::background_runtime::publish(
        jchtools_foundation::tool_catalog::CapabilityKey::CodeAgentToken, status, reason,
    );
}

struct ServicePoll {
    state: Status,
    publish_pending: bool,
    next_due: Option<Instant>,
}

impl ServicePoll {
    fn new(
        connection: Option<&rusqlite::Connection>,
        pid: u32,
        publish: impl FnOnce(&Status) -> Result<()>,
    ) -> Self {
        let state = Status {
            running: true,
            pid: Some(pid),
            interval_seconds: PERIOD.as_secs(),
            ..connection.and_then(|db| read_record(db).ok()).unwrap_or_default()
        };

        let publish_pending = match publish(&state) {
            Ok(()) => false,
            Err(error) => {
                tracing::warn!(
                    component = "codeagent",
                    event = "codeagent_status_publish_failed",
                    %error,
                    "发布初始 CodeAgent 状态失败，后台继续检查"
                );
                true
            }
        };
        Self {
            state,
            publish_pending,
            next_due: None,
        }
    }

    fn tick(
        &mut self,
        intake: &Intake,
        sync_request: &Path,
        now: Instant,
        check: impl FnOnce(&dyn Fn() -> bool) -> (Outcome, String),
        publish: impl FnOnce(&Status) -> Result<()>,
    ) {
        self.tick_with_clock(intake, sync_request, now, Instant::now, check, publish);
    }

    fn tick_with_clock(
        &mut self,
        intake: &Intake,
        sync_request: &Path,
        now: Instant,
        clock: impl Fn() -> Instant,
        check: impl FnOnce(&dyn Fn() -> bool) -> (Outcome, String),
        publish: impl FnOnce(&Status) -> Result<()>,
    ) {
        use jchtools_foundation::background_runtime::Status as RuntimeStatus;
        let scheduled = self.next_due.unwrap_or(now);
        let due = now >= scheduled;
        let manual = pending_sync(sync_request).is_some_and(|(_, progress, _)| progress == SYNC_QUEUED);
        if let Some(_work) = (manual || due || intake.refresh_requested())
            .then(|| intake.start(Task::Credential))
            .flatten()
        {
            let round = intake.refresh();
            let round_id = round.id();
            let span = jchtools_foundation::logging::operation_span_with_id("codeagent", "refresh", round_id);
            let _entered = span.enter();
            let accept = || {
                let (file, SYNC_QUEUED, request_id) = pending_sync(sync_request)? else {
                    return None;
                };
                if !mark_sync_progress(&file, SYNC_ACCEPTED) {
                    return None;
                }
                tracing::info!(event = "codeagent_manual_sync_accepted", %request_id, %round_id, "本次手动请求由此轮凭据检查完成");
                Some(request_id)
            };
            let accepted = if manual { accept() } else { None };
            let cancel_seen = std::cell::Cell::new(false);
            let cancelled = || {
                let stop = intake.stopping()
                    || (clock().max(now) < scheduled && accepted.is_none()
                        && std::sync::Arc::strong_count(&round) == 1);
                cancel_seen.set(cancel_seen.get() || stop);
                stop
            };
            if cancelled() {
                intake.cancel_refresh(&round);
            } else {
                publish_runtime(RuntimeStatus::Working, None);
                let (outcome, timestamp) = check(&cancelled);
                let finished = clock().max(now);
                let cancelled_during_check = cancel_seen.get()
                    || intake.stopping()
                    || matches!(&outcome, Err(failure)
                        if failure.result == CheckResult::TestFailed
                            && failure.detail.contains("CodeAgent 刷新已取消"));
                if due || (!cancelled_during_check && finished >= scheduled) {
                    // 保持原计划；执行中的按需检查跨过计划点时，也满足该周期。
                    let next = scheduled + PERIOD;
                    self.next_due = Some(if next > now { next } else { now + PERIOD });
                }
                if cancelled_during_check {
                    intake.cancel_refresh(&round);
                } else {
                    intake.finish_refresh(&round, outcome.is_ok(), finished);
                    let (result, detail) = match outcome {
                        Ok(result) => (result, None),
                        Err(failure) => (failure.result, Some(failure.detail)),
                    };
                    if let Some(request_id) = accepted.or_else(accept) {
                        let acknowledged = Self::acknowledge_manual(sync_request, &request_id, result, detail.as_deref());
                        tracing::info!(event = "codeagent_manual_sync_receipt", %request_id, %round_id, ?result, acknowledged, "已处理本轮手动检查回执");
                    }
                    self.state.result = result;
                    self.state.detail = detail;
                    self.state.last_check = Some(timestamp);
                    self.publish_pending = true;
                }
            }
        }
        let (runtime, reason) = if self.state.result.failed() {
            (RuntimeStatus::Failed, Some(self.state.result.text()))
        } else {
            (RuntimeStatus::Ready, None)
        };
        publish_runtime(runtime, reason);

        // 状态写入失败不取消凭据维护；正常轮询恢复后发布最新安全状态。
        if self.publish_pending {
            if let Err(error) = publish(&self.state) {
                tracing::warn!(
                    component = "codeagent",
                    event = "codeagent_status_publish_failed",
                    %error,
                    "发布 CodeAgent 状态失败，后台继续检查"
                );
            } else {
                self.publish_pending = false;
            }
        }
    }

    fn acknowledge_manual(path: &Path, request_id: &str, result: CheckResult, detail: Option<&str>) -> bool {
        let Some((file, SYNC_ACCEPTED, id)) = pending_sync(path) else {
            return false;
        };
        if id != request_id {
            return false;
        }
        // 详情先写完再提交结果字节，调用方不会读到其他轮次或半条错误。
        if let Some(message) = detail {
            if !matches!(file.seek_write(message.as_bytes(), SYNC_DETAIL_OFFSET), Ok(n) if n == message.len()) {
                tracing::warn!(event = "codeagent_manual_detail_failed", "无法写入凭证刷新错误详情");
                return false;
            }
        }
        let receipt = SYNC_RESULTS.into_iter().zip(SYNC_RESULTS_START..)
            .find_map(|(outcome, code)| (outcome == result).then_some(code));
        receipt.is_some_and(|code| mark_sync_progress(&file, code))
    }

    fn finish(self, publish: impl FnOnce(&Status) -> Result<()>) {
        let mut state = self.state;
        state.running = false;
        state.pid = None;
        // 退出绝不等待 SQLite 可写；锁与进程退出才是停止事实。
        let _ = publish(&state);
    }
}
