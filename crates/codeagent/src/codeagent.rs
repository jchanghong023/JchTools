//! CA-02～CA-08：独立本地凭据维护；SQLite 仅保存设置和去敏状态。
use crate::service_exit::{Intake, Task};
use jchtools_foundation::app_exit;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::PathBuf;
#[cfg(feature = "test-hooks")]
use std::process::{Command, Stdio};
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
const DEFAULT_INTERVAL: u64 = 60;
const SYNC_REQUEST: &str = "codeagent-service.sync";
type Result<T, E = String> = std::result::Result<T, E>;

/// 仅这些静态分类可以进入数据库、GUI 与日志，绝不传递凭据解析器错误正文。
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
}
impl CheckResult {
    pub fn text(self) -> &'static str {
        match self {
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
}

fn db() -> Result<rusqlite::Connection> {
    jchtools_foundation::xberg_settings::open(&jchtools_foundation::xberg_settings::state_dir()?)
        .map_err(|_| "CodeAgent 配置数据库不可用".into())
}

// CA-05：后台存储操作不等待 SQLite 争用，凭据检查不依赖存储即时可用。
fn service_db() -> Result<rusqlite::Connection> {
    jchtools_foundation::xberg_settings::open_with_timeout(
        &jchtools_foundation::xberg_settings::state_dir()?,
        Duration::ZERO,
    )
    .map_err(|_| "CodeAgent 配置数据库不可用".into())
}

pub fn load_interval() -> Result<u64> {
    read_interval(&db()?)
}

fn read_schedule(connection: &rusqlite::Connection) -> Result<(u64, bool)> {
    Ok((read_interval(connection)?, read_auto_sync(connection)?))
}

fn read_auto_sync(connection: &rusqlite::Connection) -> Result<bool> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='codeagent_auto_sync'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| "读取 CodeAgent 自动同步开关失败")?;
    match value.as_deref() {
        None | Some("1") => Ok(true),
        Some("0") => Ok(false),
        Some(_) => Err("CodeAgent 自动同步开关无效".into()),
    }
}

pub fn save_auto_sync(enabled: bool) -> Result<()> {
    db()?.execute(
        "INSERT INTO app_settings(key,value) VALUES('codeagent_auto_sync',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [if enabled { "1" } else { "0" }],
    ).map_err(|_| "保存 CodeAgent 自动同步开关失败")?;
    Ok(())
}

fn read_interval(connection: &rusqlite::Connection) -> Result<u64> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='codeagent_interval_seconds'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| "读取 CodeAgent 检查间隔失败")?;
    value.map_or(Ok(DEFAULT_INTERVAL), |value| parse_interval(&value))
}

pub fn parse_interval(value: &str) -> Result<u64> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("检查间隔必须为正整数秒".into());
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|seconds| *seconds > 0)
        .ok_or_else(|| "检查间隔必须为有效的正整数秒".into())
}

pub fn save_interval(value: &str) -> Result<()> {
    let seconds = parse_interval(value)?;
    db()?.execute(
        "INSERT INTO app_settings(key,value) VALUES('codeagent_interval_seconds',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [seconds.to_string()],
    ).map_err(|_| "保存 CodeAgent 检查间隔失败")?;
    tracing::info!(
        component = "codeagent",
        event = "codeagent_interval_saved",
        seconds,
        "检查间隔已保存"
    );
    Ok(())
}

fn lock_file() -> Result<File> {
    named_lock_file("codeagent-service.lock")
}

fn named_lock_file(name: &str) -> Result<File> {
    let root = jchtools_foundation::xberg_settings::state_dir()?;
    std::fs::create_dir_all(&root).map_err(|error| {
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

fn is_running() -> Result<bool> {
    let mut lock = lock_file()?;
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

fn control_lock_file() -> Result<File> {
    named_lock_file("codeagent-service-control.lock")
}

// CA-08：启动清理旧请求与维护请求串行，避免请求在启动握手中丢失。
fn control_lock() -> Result<File> {
    let lock = control_lock_file()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => return Ok(lock),
            Err(error) if is_lock_contended(&error) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                tracing::error!(event = "codeagent_lock_failed", stage = "acquire_control_lock", contended = is_lock_contended(&error), timed_out = Instant::now() >= deadline, error_type = ?error.kind(), error_code = error.raw_os_error(), "无法取得 CodeAgent 维护锁");
                return Err("取得 CodeAgent 维护锁失败".into());
            }
        }
    }
}

fn remove_stop_request() -> Result<()> {
    let path = jchtools_foundation::xberg_settings::state_dir()?.join("codeagent-service.stop");
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("清理 CodeAgent 维护请求失败".into()),
    }
}

/// CA-08：只请求本应用后台自然退出，不依赖 SQLite，不终止任何进程。
/// 返回成功前等待持锁进程退出及单实例锁释放，安装器随后才可替换/删除镜像。
pub fn stop() -> Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };

    #[cfg(feature = "test-hooks")]
    test_isolation()?;
    let _control = control_lock()?;
    if !is_running()? {
        return remove_stop_request();
    }
    let root = jchtools_foundation::xberg_settings::state_dir()?;
    let pid = std::fs::read_to_string(root.join("codeagent-service.pid"))
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|pid| *pid != 0)
        .ok_or("读取 CodeAgent 后台进程身份失败")?;
    // SAFETY: PID 由持锁的本应用实例发布；只申请同步权限，不修改或终止进程。
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    let process = if raw.is_null() {
        if std::io::Error::last_os_error().raw_os_error()
            != Some(ERROR_INVALID_PARAMETER.cast_signed())
        {
            return Err("打开 CodeAgent 后台退出等待句柄失败".into());
        }
        None // 在读取 PID 后已经自然退出。
    } else {
        // SAFETY: 本函数拥有 OpenProcess 返回的唯一有效句柄。
        Some(unsafe { OwnedHandle::from_raw_handle(raw.cast()) })
    };
    std::fs::write(root.join("codeagent-service.stop"), b"stop")
        .map_err(|_| "发送 CodeAgent 维护请求失败")?;
    if let Some(process) = process.filter(|_| !app_exit::ControlEndpoint::Background.owns_pid(pid))
    {
        // SAFETY: OwnedHandle 保证句柄在整个有界等待期间有效。
        if unsafe { WaitForSingleObject(process.as_raw_handle().cast(), 15_000) } != WAIT_OBJECT_0 {
            return Err("等待 CodeAgent 后台自然退出失败".into());
        }
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while is_running()? {
        if Instant::now() >= deadline {
            return Err("CodeAgent 后台单实例锁尚未释放".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    remove_stop_request()
}

pub fn status() -> Result<Status> {
    let connection = db()?;
    let mut state = read_status(&connection)?;
    if state.interval_seconds == 0 {
        state.interval_seconds = read_interval(&connection)?;
    }
    Ok(state)
}

/// 同一连接读取后台有效状态、已保存间隔和开关；有效间隔非零时不覆盖它。
pub fn status_with_settings() -> Result<(Status, u64, bool)> {
    let connection = db()?;
    let mut state = read_status(&connection)?;
    let (saved, auto_sync) = read_schedule(&connection)?;
    if state.interval_seconds == 0 {
        state.interval_seconds = saved;
    }
    Ok((state, saved, auto_sync))
}

fn read_status(connection: &rusqlite::Connection) -> Result<Status> {
    let mut state = read_record(connection)?;
    state.running = is_running()?;
    if !state.running {
        state.pid = None;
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
fn publish(state: &Status) -> Result<()> {
    let value = serde_json::to_string(state).map_err(|_| "编码 CodeAgent 状态失败")?;
    service_db()?.execute(
        "INSERT INTO app_settings(key,value) VALUES('codeagent_status',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [value],
    ).map_err(|_| "保存 CodeAgent 状态失败")?;
    Ok(())
}

/// CA-05：调用方只启动并观察，不拥有服务；单实例的最终裁决在服务持有的文件锁。
pub fn ensure_started() -> Result<Status> {
    if !is_running()? {
        app_exit::ControlEndpoint::Background.activate("codeagent")?;
    }
    wait_until_service_ready()
}

#[cfg(feature = "test-hooks")]
fn ensure_started_with(executable: PathBuf) -> Result<Status> {
    // 状态存储不可用不能阻止首次启动；先只观察独占锁，再读取安全状态。
    let running = is_running()?;
    if running {
        let current = status()?;
        if current.pid.is_some() {
            return Ok(current);
        }
    }
    if !running {
        use std::os::windows::process::CommandExt;
        let started = Instant::now();
        tracing::info!(event = "codeagent_service_spawn_started", executable = %executable.display(), argument = "--codeagent-service", timeout_ms = 5000, "启动 CodeAgent 独立后台");
        let child = Command::new(&executable)
            .arg("--codeagent-service")
            .creation_flags(0x0800_0000 | 0x0000_0008) // CREATE_NO_WINDOW | DETACHED_PROCESS
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                tracing::error!(event = "codeagent_service_spawn_failed", executable = %executable.display(), error_kind = ?error.kind(), error_code = ?error.raw_os_error(), elapsed_ms = started.elapsed().as_millis() as u64, "启动 CodeAgent 独立后台失败");
                "启动 CodeAgent 独立后台失败"
            })?;
        tracing::info!(
            component = "codeagent",
            event = "codeagent_service_spawned",
            peer_pid = child.id(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "CodeAgent 独立后台已启动"
        );
    }
    wait_until_service_ready()
}

fn wait_until_service_ready() -> Result<Status> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let current = status()?;
        if current.running && current.pid.is_some() {
            return Ok(current);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("CodeAgent 后台尚未就绪，请重新打开页面".into())
}

/// test-hooks 的真实入口仍使用相同的启动路径；只允许调用方指定受检主程序。
#[cfg(feature = "test-hooks")]
pub fn ensure_started_for_test(executable: PathBuf) -> Result<Status> {
    if test_isolation()?.is_none() {
        return Err("CodeAgent 测试必须配置隔离凭据、注册表及状态目录".into());
    }
    ensure_started_with(executable)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(feature = "test-hooks")]
fn test_isolation() -> Result<Option<(PathBuf, String)>> {
    let source = std::env::var_os("JCHTOOLS_TEST_CODEAGENT_CREDENTIALS");
    let registry = std::env::var_os("JCHTOOLS_TEST_CODEAGENT_REGISTRY");
    if source.is_none() && registry.is_none() {
        return Ok(None);
    }
    // 非 Unicode 值也属于已配置隔离；转换失败必须拒绝，不能当作变量未设置。
    let registry = registry.and_then(|value| value.into_string().ok());
    let source = source.map(PathBuf::from).filter(|path| path.is_absolute());
    let root = std::env::var_os("JCHTOOLS_TEST_STATE_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    match (source, registry, root) {
        (Some(source), Some(registry), Some(_))
            if registry.starts_with("Software\\JchTools\\Tests\\CodeAgent\\")
                && !registry.contains('\0') =>
        {
            Ok(Some((source, registry)))
        }
        _ => Err("CodeAgent 测试隔离配置不完整，拒绝访问真实凭据或注册表".into()),
    }
}

fn locations() -> Result<(PathBuf, String)> {
    #[cfg(feature = "test-hooks")]
    {
        if let Some(locations) = test_isolation()? {
            return Ok(locations);
        }
        if std::env::var_os("JCHTOOLS_TEST_STATE_DIR").is_some() {
            return Err("缺少隔离凭据，拒绝访问用户注册表".into());
        }
    }
    let profile = jchtools_foundation::logging::environment_var("USERPROFILE")
        .ok_or("无法定位当前用户凭据目录")?;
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
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(ciphertext.len()).map_err(|_| CheckResult::DecryptFailed)?,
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
        return Err(CheckResult::DecryptFailed);
    }
    if output.pbData.is_null() {
        return Err(CheckResult::DecryptFailed);
    }
    // SAFETY: DPAPI 输出是 cbData 字节的有效分配；释放前清除本机明文缓冲区。
    let bytes = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let token = std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| CheckResult::InvalidUtf8);
    for byte in bytes {
        // SAFETY: byte 是上述有效输出缓冲区中独占借用的可写字节。
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    // SAFETY: 该指针由 DPAPI 分配，已停止访问且只释放一次。
    unsafe { LocalFree(output.pbData.cast()) };
    token
}

struct RegistryKey(HKEY);
impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: 句柄由 RegCreateKeyExW 成功打开或创建且只关闭一次。
        unsafe { RegCloseKey(self.0) };
    }
}

fn update_registry(subkey: &str, token: &str) -> std::result::Result<CheckResult, CheckResult> {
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
            return Err(CheckResult::RegistryFailed);
        }
        let subkey = wide(subkey);
        let name = wide(VALUE_NAME);
        let value = wide(token);
        let mut raw = std::ptr::null_mut();
        // SAFETY: 凭据已成功解密；仅打开或创建当前用户目标键，生产路径固定为 Environment。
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
        tracing::debug!(
            event = "codeagent_registry_stage",
            stage = "create_or_open",
            error_code = code,
            view = "default",
            value_name = VALUE_NAME,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "注册表操作完成"
        );
        if code != ERROR_SUCCESS {
            return Err(CheckResult::RegistryFailed);
        }
        let key = RegistryKey(raw);
        let mut kind = 0;
        let mut size = 0;
        // SAFETY: 句柄有效，名称以 NUL 结尾；本次只写入类型与所需字节数。
        let queried = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                &raw mut kind,
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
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
            return Err(CheckResult::RegistryFailed);
        }
        if queried == ERROR_SUCCESS && kind == REG_SZ && size as usize == value.len() * 2 {
            let mut current = vec![0u16; value.len()];
            // SAFETY: 缓冲区按查询所得字节数分配，名称和句柄在调用期间有效。
            let code = unsafe {
                RegQueryValueExW(
                    key.0,
                    name.as_ptr(),
                    std::ptr::null(),
                    &raw mut kind,
                    current.as_mut_ptr().cast(),
                    &raw mut size,
                )
            };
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
                return Err(CheckResult::RegistryFailed);
            }
            if kind == REG_SZ && current == value {
                return Ok(CheckResult::Unchanged);
            }
        }
        let size = u32::try_from(value.len() * 2).map_err(|_| CheckResult::RegistryFailed)?;
        // SAFETY: UTF-16 REG_SZ 包含终止 NUL，size 为真实字节数。
        let code =
            unsafe { RegSetValueExW(key.0, name.as_ptr(), 0, REG_SZ, value.as_ptr().cast(), size) };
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
            return Err(CheckResult::RegistryFailed);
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

/// CA-03 / CA-07：全部读取与解密完成后才可能写注册表；失败不触碰已有值。
pub fn check_once() -> CheckResult {
    synchronize(|| {})
}

#[cfg(all(test, feature = "realtest"))]
mod credential_source;

#[cfg(all(test, feature = "realtest"))]
pub(crate) fn check_local_credentials() -> CheckResult {
    synchronize_with(credential_source::read_local_credentials, || {})
}

pub(crate) fn sync_now() -> bool {
    !check_once().failed() && read_token().is_ok()
}

/// 由 GUI 工作线程请求一次本地检查。请求文件在后台发布检查结果后移除。
pub fn sync_local_now() -> Result<()> {
    if app_exit::paused() {
        return Err("应用正在退出，暂不受理 CodeAgent 凭据同步".into());
    }
    ensure_started()?;
    let request = jchtools_foundation::xberg_settings::state_dir()?.join(SYNC_REQUEST);
    File::create_new(&request).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            "CodeAgent 凭据同步正在进行"
        } else {
            "发送 CodeAgent 凭据同步请求失败"
        }
    })?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !request
            .try_exists()
            .map_err(|_| "读取 CodeAgent 同步进度失败")?
        {
            return Ok(());
        }
        if !is_running()? {
            return Err("CodeAgent 后台已停止，未完成凭据同步".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("等待 CodeAgent 凭据同步结果超时".into())
}

#[cfg(feature = "test-hooks")]
pub fn check_observed_for_test(after_read: impl FnOnce()) -> Result<CheckResult> {
    test_isolation()?.ok_or("测试需要隔离凭据和注册表")?;
    Ok(synchronize(after_read))
}

pub(crate) fn read_token() -> Result<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_SZ};
    let (_, registry) = locations()?;
    let operation_id = jchtools_foundation::logging::new_operation_id();
    tracing::debug!(event = "codeagent_registry_read_requested", %operation_id, key = %registry, value_name = VALUE_NAME, "请求读取注册表凭据");
    let registry = wide(&registry);
    let name = wide(VALUE_NAME);
    let mut size = 0;
    // SAFETY: 名称以 NUL 结束，空缓冲区仅查询当前用户 REG_SZ 所需字节数。
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            registry.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    if code != ERROR_SUCCESS || !(4..=65_536).contains(&size) || !size.is_multiple_of(2) {
        tracing::warn!(event = "codeagent_registry_read_failed", %operation_id, stage = "size", error_code = code, size, "读取注册表凭据失败");
        return Err("本机凭据不可用".into());
    }
    let mut value = vec![0u16; size as usize / 2];
    // SAFETY: 缓冲区按上次返回的字节数分配，长度变化时以本次返回码及实际大小为准。
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            registry.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            value.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    if code != ERROR_SUCCESS || size <= 2 || !size.is_multiple_of(2) {
        tracing::warn!(event = "codeagent_registry_read_failed", %operation_id, stage = "value", error_code = code, size, "读取注册表凭据失败");
        return Err("本机凭据不可用".into());
    }
    let result =
        String::from_utf16(&value[..size as usize / 2 - 1]).map_err(|_| "本机凭据格式无效".into());
    tracing::debug!(event = "codeagent_registry_read_completed", %operation_id, success = result.is_ok(), size, "注册表凭据读取结束");
    result
}

fn synchronize(after_read: impl FnOnce()) -> CheckResult {
    synchronize_with(|source| std::fs::read(source), after_read)
}

fn synchronize_with(
    read: impl FnOnce(&std::path::Path) -> std::io::Result<Vec<u8>>,
    after_read: impl FnOnce(),
) -> CheckResult {
    // CS-06：周期与按需使用同一把锁，从读取文件前一直持有到注册表写入完成。
    static SYNC: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SYNC
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let span = jchtools_foundation::logging::operation_span("codeagent", "check");
    let _entered = span.enter();
    tracing::info!(event = "codeagent_check_started", "CodeAgent 检查开始");
    let result = (|| {
        let (source, registry) = locations().map_err(|_| CheckResult::ReadFailed)?;
        let started = Instant::now();
        tracing::debug!(event = "codeagent_source_read_requested", path = %source.display(), "读取凭据来源文件");
        let bytes = read(&source).map_err(|error| {
            tracing::warn!(event = "codeagent_source_read_failed", path = %source.display(), error_kind = ?error.kind(), error_code = ?error.raw_os_error(), elapsed_ms = started.elapsed().as_millis() as u64, "读取凭据来源文件失败");
            CheckResult::ReadFailed
        })?;
        tracing::debug!(event = "codeagent_source_read_completed", path = %source.display(), bytes = bytes.len(), elapsed_ms = started.elapsed().as_millis() as u64, "凭据来源文件读取完成");
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| CheckResult::DecodeFailed)?;
        let encoded = value
            .get("idaasOAuth")
            .and_then(|oauth| oauth.get("xAuthToken"))
            .and_then(serde_json::Value::as_str)
            .ok_or(CheckResult::DecodeFailed)?;
        let decrypt_started = Instant::now();
        tracing::debug!(event = "codeagent_decrypt_requested", path = %source.display(), "开始解码和解密凭据");
        let token = decode_base64(encoded).and_then(|bytes| decrypt_token(&bytes)).inspect_err(|result| {
            tracing::warn!(event = "codeagent_decrypt_failed", path = %source.display(), ?result, elapsed_ms = decrypt_started.elapsed().as_millis() as u64, "凭据解码或解密失败");
        })?;
        tracing::debug!(event = "codeagent_decrypt_completed", path = %source.display(), elapsed_ms = decrypt_started.elapsed().as_millis() as u64, "凭据解密完成");
        after_read();
        update_registry(&registry, &token)
    })()
    .unwrap_or_else(|result| result);
    if result.failed() {
        tracing::warn!(event = "codeagent_check_failed", result = ?result, "CodeAgent 检查失败，保留已有 Token");
    } else {
        tracing::info!(event = "codeagent_check_completed", result = ?result, "CodeAgent 检查完成");
    }
    result
}

/// CA-04 / CA-05：后台拥有锁到退出，GUI 生命周期与本循环无关；维护期间不等待重启。
pub fn serve() -> Result<()> {
    #[cfg(feature = "test-hooks")]
    test_isolation()?;
    let control = control_lock_file()?;
    let control = match try_acquire_lock(
        control,
        "codeagent_service_maintenance_active",
        "CodeAgent 正在维护，后台不启动",
        "取得 CodeAgent 维护锁失败",
    ) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(()),
        Err(error) => return Err(error),
    };
    let lock = lock_file()?;
    let lock = match try_acquire_lock(
        lock,
        "codeagent_service_already_running",
        "CodeAgent 后台已在运行",
        "取得 CodeAgent 后台单实例锁失败",
    ) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(()),
        Err(error) => return Err(error),
    };
    remove_stop_request()?;
    let root = jchtools_foundation::xberg_settings::state_dir()?;
    let stop_request = root.join("codeagent-service.stop");
    let sync_request = root.join(SYNC_REQUEST);
    std::fs::write(
        root.join("codeagent-service.pid"),
        std::process::id().to_string(),
    )
    .map_err(|_| "发布 CodeAgent 后台进程身份失败")?;
    // 锁保持到服务进程真正结束（包括 main 的日志刷盘），不在 serve 返回时提前释放。
    static PROCESS_LOCK: std::sync::OnceLock<File> = std::sync::OnceLock::new();
    let hosted_lock = if app_exit::hosting_modules() {
        Some(lock)
    } else {
        PROCESS_LOCK
            .set(lock)
            .map_err(|_| "CodeAgent 后台进程锁已登记")?;
        None
    };
    drop(control);
    let intake = Intake::default();
    let listener = intake.clone();
    let lifetime = app_exit::listen_module(move |phase| Ok(listener.phase(phase)))?;
    let connection = service_db().ok();
    let (interval_seconds, mut auto_sync) = connection
        .as_ref()
        .and_then(|db| read_schedule(db).ok())
        .unwrap_or_else(|| {
            tracing::warn!(
                component = "codeagent",
                event = "codeagent_schedule_read_failed",
                "读取初始 CodeAgent 同步设置失败，暂时使用默认设置"
            );
            (DEFAULT_INTERVAL, true)
        });
    let mut state = Status {
        running: true,
        pid: Some(std::process::id()),
        interval_seconds,
        ..connection
            .and_then(|db| read_record(&db).ok())
            .unwrap_or_default()
    };
    let mut publish_pending = publish(&state).is_err();
    if publish_pending {
        tracing::warn!(
            component = "codeagent",
            event = "codeagent_status_publish_failed",
            "发布初始 CodeAgent 状态失败，后台继续检查"
        );
    }
    tracing::info!(
        component = "codeagent",
        event = "codeagent_service_started",
        "CodeAgent 后台开始运行"
    );
    let sharing = crate::sharing::start(root, intake.clone());
    let mut last_check = None;
    let mut sync_pending = false;
    let exiting = loop {
        if intake.stopping() {
            break true;
        }
        if stop_request.exists() {
            break false;
        }
        match service_db().and_then(|db| read_schedule(&db)) {
            Ok((interval, enabled)) => {
                publish_pending |= state.interval_seconds != interval;
                state.interval_seconds = interval;
                auto_sync = enabled;
            }
            Err(_) => {
                tracing::warn!(
                    component = "codeagent",
                    event = "codeagent_schedule_read_failed",
                    "读取 CodeAgent 同步设置失败，继续使用上次有效设置"
                );
            }
        }
        let manual = !sync_pending && sync_request.exists();
        let due = auto_sync
            && last_check
                .is_none_or(|last: Instant| last.elapsed().as_secs() >= state.interval_seconds);
        if let Some(_work) = (manual || due)
            .then(|| intake.start(Task::Credential))
            .flatten()
        {
            sync_pending |= manual;
            state.result = check_once();
            state.last_check = Some(chrono::Local::now().to_rfc3339());
            last_check = Some(Instant::now());
            publish_pending = true;
        }
        // 状态写入失败不取消凭据维护；正常轮询恢复后发布最新安全状态。
        if publish_pending {
            if publish(&state).is_ok() {
                publish_pending = false;
            } else {
                tracing::warn!(
                    component = "codeagent",
                    event = "codeagent_status_publish_failed",
                    "发布 CodeAgent 状态失败，后台继续检查"
                );
            }
        }
        if sync_pending && !publish_pending && std::fs::remove_file(&sync_request).is_ok() {
            sync_pending = false;
        }
        // 每秒读取设置及请求；未到期且没有手动请求时不读取凭据。
        std::thread::sleep(Duration::from_secs(1));
    };

    drop(sharing);
    if exiting {
        // 未受理的手动同步不应在下一轮正常启动时补做。
        let _ = std::fs::remove_file(&sync_request);
    }
    state.running = false;
    state.pid = None;
    // 退出绝不等待 SQLite 可写；锁与进程退出才是停止事实。
    let _ = publish(&state);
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
