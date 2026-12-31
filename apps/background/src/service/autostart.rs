//! 注册表开机自启动项（HKCU Run）读写与归类（O-15 / S8-05）。

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::protocol;

mod install;
pub use install::maintenance_autostart;

use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS},
    Security::SECURITY_ATTRIBUTES,
    System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    },
};
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const APPROVAL_KEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
pub(super) const VALUE: &str = "JchToolsSnapOcr";
const LOGIN_ARGS: &str = " --service--autostart";
const RUN_MAX_BYTES: u32 = 32_768;

fn login_command(exe: &Path) -> String {
    format!("\"{}\"{LOGIN_ARGS}", exe.display())
}

/// 测试子键派生：资产根经 SHA-256 摘要映射为专属子键，相对根直接拒绝；
/// 无覆盖时按进程号隔离。纯路径逻辑，不访问注册表。
pub(super) fn test_registry_path(root: Option<std::ffi::OsString>) -> Result<String, String> {
    match root {
        Some(root) => {
            let root = PathBuf::from(root);
            if !root.is_absolute() {
                return Err("测试截图资产目录必须为绝对路径".into());
            }
            let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
            Ok(format!(
                r"Software\JchTools\Tests\SnapOcr\{}",
                hex::encode(digest)
            ))
        }
        None => Ok(format!(
            r"Software\JchTools\Tests\SnapOcr\unit-{}",
            std::process::id()
        )),
    }
}

// 测试自启只写非 Run 子键，避免资产探测和单测更改用户登录启动项。
pub(super) fn autostart_registry_path() -> Result<String, String> {
    registry_path_for(cfg!(test), || {
        std::env::var_os("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT")
    })
}

fn registry_path_for(
    isolated: bool,
    asset_root: impl FnOnce() -> Option<std::ffi::OsString>,
) -> Result<String, String> {
    if isolated {
        return test_registry_path(asset_root());
    }
    Ok(RUN_KEY.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StoredAutostartValue {
    Absent,
    Corrupt,
    Command(String),
}

pub(super) fn approval_registry_path(run_path: &str) -> String {
    if run_path == RUN_KEY {
        APPROVAL_KEY.to_owned()
    } else {
        format!("{run_path}\\StartupApproved")
    }
}

/// 该边界只封装 HKCU 中本产品值的原始读写；启动项判定留在上层。
trait Registry {
    type Key;
    fn open(&self, path: &str, access: u32) -> Result<Self::Key, u32>;
    fn create(&self, path: &str) -> Result<Self::Key, u32>;
    fn query(&self, key: &Self::Key, data: Option<&mut [u8]>) -> (u32, u32, u32);
    fn set(&self, key: &Self::Key, value: &[u16], length: u32) -> u32;
    fn delete(&self, key: &Self::Key) -> u32;
}

type OpenKey = unsafe extern "system" fn(HKEY, *const u16, u32, u32, *mut HKEY) -> u32;
type CreateKey = unsafe extern "system" fn(
    HKEY,
    *const u16,
    u32,
    *const u16,
    u32,
    u32,
    *const SECURITY_ATTRIBUTES,
    *mut HKEY,
    *mut u32,
) -> u32;
type QueryValue =
    unsafe extern "system" fn(HKEY, *const u16, *const u32, *mut u32, *mut u8, *mut u32) -> u32;
type SetValue = unsafe extern "system" fn(HKEY, *const u16, u32, u32, *const u8, u32) -> u32;
type DeleteValue = unsafe extern "system" fn(HKEY, *const u16) -> u32;
type CloseKey = unsafe extern "system" fn(HKEY) -> u32;

struct RegistryApi {
    open: OpenKey,
    create: CreateKey,
    query: QueryValue,
    set: SetValue,
    delete: DeleteValue,
    close: CloseKey,
}

const SYSTEM_REGISTRY: RegistryApi = RegistryApi {
    open: RegOpenKeyExW,
    create: RegCreateKeyExW,
    query: RegQueryValueExW,
    set: RegSetValueExW,
    delete: RegDeleteValueW,
    close: RegCloseKey,
};

struct RegistryKey(HKEY, CloseKey);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: 只有成功打开的句柄才构造 RegistryKey。
        unsafe { (self.1)(self.0) };
    }
}

impl Registry for RegistryApi {
    type Key = RegistryKey;

    fn open(&self, path: &str, access: u32) -> Result<Self::Key, u32> {
        let path = protocol::wide(path);
        let mut key = std::ptr::null_mut();
        // SAFETY: HKCU、NUL 结尾路径和栈上的输出指针有效。
        let status =
            unsafe { (self.open)(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &raw mut key) };
        if status == ERROR_SUCCESS {
            Ok(RegistryKey(key, self.close))
        } else {
            Err(status)
        }
    }

    fn create(&self, path: &str) -> Result<Self::Key, u32> {
        let path = protocol::wide(path);
        let mut key = std::ptr::null_mut();
        // SAFETY: HKCU、NUL 结尾路径和栈上的输出指针有效。
        let status = unsafe {
            (self.create)(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                0,
                std::ptr::null_mut(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                std::ptr::null(),
                &raw mut key,
                std::ptr::null_mut(),
            )
        };
        if status == ERROR_SUCCESS {
            Ok(RegistryKey(key, self.close))
        } else {
            Err(status)
        }
    }

    fn query(&self, key: &Self::Key, data: Option<&mut [u8]>) -> (u32, u32, u32) {
        let name = protocol::wide(VALUE);
        let (mut size, data) = data.map_or((0, std::ptr::null_mut()), |data| {
            (data.len() as u32, data.as_mut_ptr())
        });
        let mut kind = 0;
        // SAFETY: key 仍打开；data 为指定容量的可写切片或空指针。
        let status = unsafe {
            (self.query)(
                key.0,
                name.as_ptr(),
                std::ptr::null_mut(),
                &raw mut kind,
                data,
                &raw mut size,
            )
        };
        (status, kind, size)
    }

    fn set(&self, key: &Self::Key, value: &[u16], length: u32) -> u32 {
        let name = protocol::wide(VALUE);
        // SAFETY: key 仍打开；value 已追加 NUL 且 length 是已核查的字节长。
        unsafe {
            (self.set)(
                key.0,
                name.as_ptr(),
                0,
                REG_SZ,
                value.as_ptr().cast(),
                length,
            )
        }
    }

    fn delete(&self, key: &Self::Key) -> u32 {
        let name = protocol::wide(VALUE);
        // SAFETY: key 仍打开，name 以 NUL 结尾。
        unsafe { (self.delete)(key.0, name.as_ptr()) }
    }
}

fn is_system_disabled(registry: &impl Registry, run_path: &str) -> Result<bool, String> {
    read_system_approval(registry, &approval_registry_path(run_path))
}

fn read_system_approval(registry: &impl Registry, approval_path: &str) -> Result<bool, String> {
    let opened = registry.open(approval_path, KEY_QUERY_VALUE);
    let (result, stage, status, kind, size) = match opened {
        Err(ERROR_FILE_NOT_FOUND) => (Ok(false), "open", ERROR_FILE_NOT_FOUND, 0, 0),
        Err(status) => (
            Err("无法读取 Windows 登录启动状态"),
            "open",
            status,
            0,
            0,
        ),
        Ok(key) => {
            let mut data = [0u8; 12];
            let (status, kind, size) = registry.query(&key, Some(&mut data));
            let result = match status {
                ERROR_FILE_NOT_FOUND => Ok(false),
                // Windows 使用 02/06 开启、03/07 禁用。未知格式时不冒报开关已启用。
                ERROR_SUCCESS if kind == REG_BINARY && size == data.len() as u32 => match data[0] {
                    2 | 6 => Ok(false),
                    3 | 7 => Ok(true),
                    _ => Err("Windows 登录启动状态无法识别"),
                },
                ERROR_SUCCESS | ERROR_MORE_DATA => Err("Windows 登录启动状态无法识别"),
                _ => Err("无法读取 Windows 登录启动状态"),
            };
            (result, "query", status, kind, size)
        }
    };
    match result {
        Ok(disabled) => tracing::debug!(component = "snap_autostart", event = "startup_approval_read",
            root = "HKCU", subkey = approval_path, value_name = VALUE, view = "default",
            stage, status, value_type = kind, size, disabled),
        Err(error) => tracing::warn!(component = "snap_autostart", event = "startup_approval_failed",
            root = "HKCU", subkey = approval_path, value_name = VALUE, view = "default",
            stage, status, value_type = kind, size, error),
    }
    result.map_err(str::to_owned)
}

fn clear_system_approval(registry: &impl Registry, run_path: &str) -> Result<(), String> {
    clear_approval_at(registry, &approval_registry_path(run_path))
}

fn clear_approval_at(registry: &impl Registry, approval_path: &str) -> Result<(), String> {
    let request_id = crate::logging::new_operation_id();
    let started = std::time::Instant::now();
    let span = tracing::info_span!(
        "startup_approval_delete", %request_id, attempt = 1, root = "HKCU",
        subkey = approval_path, value_name = VALUE, view = "default", value_type = REG_BINARY
    );
    let _entered = span.enter();
    tracing::info!(event = "startup_approval_delete_started", stage = "open", access = KEY_SET_VALUE);
    let (stage, status) = match registry.open(approval_path, KEY_SET_VALUE) {
        Err(status) => ("open", status),
        Ok(key) => {
            tracing::info!(event = "startup_approval_open_result", stage = "open", status = ERROR_SUCCESS);
            tracing::info!(event = "startup_approval_value_delete_started", stage = "delete");
            ("delete", registry.delete(&key))
        }
    };
    let elapsed_ms = crate::logging::elapsed_ms(started);
    if matches!(status, ERROR_SUCCESS | ERROR_FILE_NOT_FOUND) {
        tracing::info!(event = "startup_approval_delete_completed", stage, status, elapsed_ms,
            result = if status == ERROR_SUCCESS { "deleted" } else { "absent" });
        Ok(())
    } else {
        tracing::error!(event = "startup_approval_delete_failed", stage, status, elapsed_ms);
        Err(format!("无法清理 Windows 登录启动审批（{stage}，Windows 代码 {status}）"))
    }
}

fn read_autostart_value(
    registry: &impl Registry,
    registry_path: &str,
) -> Result<StoredAutostartValue, String> {
    let request_id = crate::logging::new_operation_id();
    let started = std::time::Instant::now();
    tracing::debug!(component = "snap_autostart", event = "registry_read_started", operation_id = %request_id, request_id = %request_id, attempt = 1, root = "HKCU", subkey = registry_path, value_name = VALUE, view = "default", "读取开机启动项");
    let opened = registry.open(registry_path, KEY_QUERY_VALUE);
    let status = opened.as_ref().err().copied().unwrap_or(ERROR_SUCCESS);
    tracing::debug!(component = "snap_autostart", event = "registry_open_result", operation_id = %request_id, request_id = %request_id, attempt = 1, status, "注册表打开结果");
    let key = match opened {
        Ok(key) => key,
        Err(ERROR_FILE_NOT_FOUND) => {
            tracing::debug!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "open", status, outcome = "absent", elapsed_ms = started.elapsed().as_millis() as u64);
            return Ok(StoredAutostartValue::Absent);
        }
        Err(_) => {
            tracing::warn!(component = "snap_autostart", event = "registry_read_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "open", status, elapsed_ms = started.elapsed().as_millis() as u64);
            return Err("无法读取当前用户开机启动项".into());
        }
    };
    let (code, ty, size) = registry.query(&key, None);
    tracing::debug!(component = "snap_autostart", event = "registry_query_metadata", operation_id = %request_id, request_id = %request_id, attempt = 1, status = code, value_type = ty, size, "注册表值元数据");
    if code == ERROR_FILE_NOT_FOUND {
        tracing::debug!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "metadata", status = code, outcome = "absent", elapsed_ms = started.elapsed().as_millis() as u64);
        return Ok(StoredAutostartValue::Absent);
    }
    if code != ERROR_SUCCESS {
        tracing::warn!(component = "snap_autostart", event = "registry_read_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "metadata", status = code, elapsed_ms = started.elapsed().as_millis() as u64);
        return Err("开机启动项类型无效".into());
    }
    if ty != REG_SZ || size > RUN_MAX_BYTES {
        tracing::info!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "metadata", status = code, outcome = "invalid", value_type = ty, size, elapsed_ms = started.elapsed().as_millis() as u64);
        // O-15：已存在但类型/大小无效的值只报告损坏，读取不改写，
        // 也不阻止托盘与热键启动；真实注册表查询失败仍由上方报错。
        return Ok(StoredAutostartValue::Corrupt);
    }
    let mut data = vec![0u8; size as usize];
    let (status, kind, size) = registry.query(&key, Some(&mut data));
    drop(key);
    if status != ERROR_SUCCESS {
        tracing::warn!(component = "snap_autostart", event = "registry_read_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "data", status, elapsed_ms = started.elapsed().as_millis() as u64);
        return Err("无法读取当前用户开机启动项".into());
    }
    // 原值可能在两次查询之间被替换，不能把其他类型的字节当作启动命令。
    if kind != REG_SZ {
        tracing::info!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "data", status, outcome = "invalid", value_type = kind, size, elapsed_ms = started.elapsed().as_millis() as u64);
        return Ok(StoredAutostartValue::Corrupt);
    }
    let command = data.get(..size as usize).and_then(|bytes| {
        let (pairs, remainder) = bytes.as_chunks::<2>();
        if !remainder.is_empty() {
            return None;
        }
        let units = pairs.strip_suffix(&[[0; 2]])?;
        let mut command = String::with_capacity(units.len());
        for character in char::decode_utf16(units.iter().copied().map(u16::from_le_bytes)) {
            let character = character.ok()?;
            if character == '\0' {
                return None;
            }
            command.push(character);
        }
        Some(command)
    });
    let Some(command) = command else {
        tracing::info!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "data", status, outcome = "invalid", value_type = kind, size, elapsed_ms = started.elapsed().as_millis() as u64);
        return Ok(StoredAutostartValue::Corrupt);
    };
    if let Some((path, _)) = quoted_target(&command) {
        tracing::debug!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "data", status, outcome = "success", path = %path.display(), elapsed_ms = started.elapsed().as_millis() as u64);
    } else {
        tracing::info!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "data", status, outcome = "invalid", elapsed_ms = started.elapsed().as_millis() as u64);
    }
    Ok(StoredAutostartValue::Command(command))
}
pub(super) fn set_autostart(enabled: bool) -> Result<(), String> {
    set_at_path(autostart_registry_path, set_autostart_value, enabled)
}

fn set_at_path(
    path: impl FnOnce() -> Result<String, String>,
    set: impl FnOnce(&str, bool) -> Result<(), String>,
    enabled: bool,
) -> Result<(), String> {
    set(&path()?, enabled)
}

pub(super) fn set_autostart_value(registry_path: &str, enabled: bool) -> Result<(), String> {
    update_for_exe(
        &SYSTEM_REGISTRY,
        registry_path,
        std::env::current_exe(),
        enabled,
    )
}

fn update_for_exe(
    registry: &impl Registry,
    registry_path: &str,
    executable: std::io::Result<PathBuf>,
    enabled: bool,
) -> Result<(), String> {
    let exe = executable.map_err(|_| "无法定位截图服务程序".to_string())?;
    update_value(registry, registry_path, &exe, enabled)
}

fn update_value(
    registry: &impl Registry,
    registry_path: &str,
    exe: &Path,
    enabled: bool,
) -> Result<(), String> {
    let previous = registry_value(registry, registry_path, exe)?;
    if previous == AutostartValue::Other {
        return Err("其他副本或程序已占用登录启动项；请先在原副本关闭登录启动".into());
    }
    let clear_approval = if enabled {
        match previous {
            AutostartValue::Current => return Ok(()),
            AutostartValue::SystemDisabled => {
                return clear_system_approval(registry, registry_path)
            }
            _ => is_system_disabled(registry, registry_path)?,
        }
    } else {
        false
    };
    let request_id = crate::logging::new_operation_id();
    let started = std::time::Instant::now();
    tracing::info!(component = "snap_autostart", event = "registry_update_started", operation_id = %request_id, request_id = %request_id, attempt = 1, root = "HKCU", subkey = registry_path, value_name = VALUE, view = "default", enabled, "更新开机启动项");
    let value = if enabled {
        let bytes = protocol::wide(&login_command(exe));
        let length = bytes
            .len()
            .checked_mul(2)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "开机启动路径过长".to_string())?;
        Some((bytes, length))
    } else {
        None
    };
    // Windows Run 项仅修改本功能的值，不动其他应用。
    let key = registry.create(registry_path).map_err(|open_status| {
        tracing::warn!(component = "snap_autostart", event = "registry_update_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "open", status = open_status, elapsed_ms = started.elapsed().as_millis() as u64, "注册表打开失败");
        "无法打开当前用户开机启动项".to_owned()
    })?;
    let status = if let Some((bytes, length)) = value.as_ref() {
        registry.set(&key, bytes, *length)
    } else {
        let code = registry.delete(&key);
        if code == ERROR_FILE_NOT_FOUND {
            ERROR_SUCCESS
        } else {
            code
        }
    };
    drop(key);
    if status != ERROR_SUCCESS {
        tracing::warn!(component = "snap_autostart", event = "registry_update_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = if enabled { "write" } else { "delete" }, status, enabled, elapsed_ms = started.elapsed().as_millis() as u64, "注册表更新失败");
        return Err("开机启动设置更新失败".into());
    }
    // 先保存有效命令，再解除禁用。写入失败须保留 Windows 的禁用状态；
    // 解除失败则有效命令仍然禁用，用户重试时只需解除禁用。
    if clear_approval {
        clear_system_approval(registry, registry_path)?;
    }
    tracing::info!(component = "snap_autostart", event = "registry_update_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = if enabled { "write" } else { "delete" }, status, enabled, verified = false, elapsed_ms = started.elapsed().as_millis() as u64, "注册表更新已返回，未验证生效");
    Ok(())
}
#[cfg(test)]
fn enabled_state(value: Result<AutostartValue, String>) -> bool {
    matches!(value, Ok(AutostartValue::Current))
}

/// 开机启动 Run 值的归类（S8-05）：只认「命令行可解析且属于本服务」的值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AutostartValue {
    /// 值不存在：未启用。
    Absent,
    /// 命令行可解析且路径即当前程序：有效启用。
    Current,
    /// 本安装的 Run 命令仍存在，但 Windows 已禁用。
    SystemDisabled,
    /// 有效命令指向另一副本或程序；安装器可核验旧路径，后台不能猜测归属。
    Other,
    /// 值存在但不能解析为有效启动命令，读取时不修复。
    Corrupt,
}

impl AutostartValue {
    pub(super) fn warning(self) -> Option<&'static str> {
        match self {
            Self::Other => Some("其他副本或程序已占用登录启动项；请先在原副本关闭登录启动"),
            Self::Corrupt => Some("登录启动项已损坏；可在设置中重新保存"),
            Self::SystemDisabled => Some("Windows 已关闭登录启动；可在设置或托盘中重新开启"),
            Self::Current | Self::Absent => None,
        }
    }
}

/// 显式保存必须落实开关；损坏的本功能启动项不能仅因「显示关闭」而跳过删除。
pub(super) fn autostart_update_required(previous: AutostartValue, enabled: bool) -> bool {
    previous == AutostartValue::Corrupt || (previous == AutostartValue::Current) != enabled
}

fn quoted_target(raw: &str) -> Option<(&Path, &str)> {
    let (path, args) = raw.trim_start().strip_prefix('"')?.split_once('"')?;
    let path = Path::new(path);
    (path.is_absolute() && path.file_name().is_some()).then_some((path, args))
}

/// Run 原始值 + 当前程序路径 → 归类（纯函数，供单测）。
pub(super) fn classify_autostart(raw: Option<&str>, current_exe: &Path) -> AutostartValue {
    let Some(raw) = raw else {
        return AutostartValue::Absent;
    };
    let Some((exe, args)) = quoted_target(raw) else {
        return AutostartValue::Corrupt;
    };
    let same = exe
        .to_string_lossy()
        .eq_ignore_ascii_case(&current_exe.to_string_lossy());
    if !same {
        AutostartValue::Other
    } else if args == LOGIN_ARGS {
        AutostartValue::Current
    } else {
        AutostartValue::Corrupt
    }
}

pub(super) fn autostart_value() -> Result<AutostartValue, String> {
    autostart_value_for(
        &SYSTEM_REGISTRY,
        std::env::current_exe(),
        autostart_registry_path,
    )
}

fn autostart_value_for(
    registry: &impl Registry,
    executable: std::io::Result<PathBuf>,
    path: impl FnOnce() -> Result<String, String>,
) -> Result<AutostartValue, String> {
    let current = executable.map_err(|_| "无法定位截图服务程序".to_string())?;
    registry_value(registry, &path()?, &current)
}

fn registry_value(
    registry: &impl Registry,
    registry_path: &str,
    current: &Path,
) -> Result<AutostartValue, String> {
    let state = match read_autostart_value(registry, registry_path)? {
        StoredAutostartValue::Absent => AutostartValue::Absent,
        StoredAutostartValue::Corrupt => AutostartValue::Corrupt,
        StoredAutostartValue::Command(command) => classify_autostart(Some(&command), current),
    };
    if state == AutostartValue::Current && is_system_disabled(registry, registry_path)? {
        Ok(AutostartValue::SystemDisabled)
    } else {
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    const LEGACY_BACKGROUND: &str = r"C:\Program Files\秒启\snap-ocr-worker.exe";
    const INSTALL: &str = r"C:\Program Files\秒启";
    const BACKGROUND: &str = r"C:\Program Files\秒启\JchTools.Background.exe";
    const FAILED: u32 = 5;
    type Values = HashMap<String, Option<(u32, Vec<u8>)>>;

    thread_local! {
        static SIM_REGISTRY: MemoryRegistry = MemoryRegistry::default();
        static OPEN_KEYS: RefCell<HashMap<HKEY, OpenKeyData>> = RefCell::new(HashMap::new());
        static NEXT_KEY: Cell<usize> = const { Cell::new(1) };
        static DENY_CREATE: Cell<bool> = const { Cell::new(false) };
    }

    #[derive(Clone)]
    struct OpenKeyData {
        path: String,
        rights: u32,
    }

    // 安全契约：测试注册表与生产使用同一 NUL 终止的宽字符串边界。
    unsafe fn read_wide(ptr: *const u16) -> String {
        let mut len = 0;
        // SAFETY: 调用者提供活跃且 NUL 终止的宽字符串。
        while unsafe { *ptr.wrapping_add(len) } != 0 {
            len += 1;
        }
        // SAFETY: len 不包含终止符，区域仍在同一个宽字符串内。
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
    }

    fn issue_key(path: String, rights: u32) -> HKEY {
        let token = NEXT_KEY.with(|next| {
            let id = next.get();
            next.set(id + 1);
            std::ptr::without_provenance_mut(id)
        });
        OPEN_KEYS.with(|keys| {
            let _ = keys
                .borrow_mut()
                .insert(token, OpenKeyData { path, rights });
        });
        token
    }

    unsafe extern "system" fn open_key(
        root: HKEY,
        path: *const u16,
        _: u32,
        rights: u32,
        out: *mut HKEY,
    ) -> u32 {
        if root != HKEY_CURRENT_USER {
            return FAILED;
        }
        // SAFETY: open 接收活跃的 NUL 结尾路径。
        let path = unsafe { read_wide(path) };
        match SIM_REGISTRY.with(|registry| registry.open(&path, rights)) {
            Ok(path) => {
                // SAFETY: out 指向调用者的 HKEY 栈变量。
                unsafe { out.write(issue_key(path, rights)) };
                ERROR_SUCCESS
            }
            Err(error) => error,
        }
    }

    unsafe extern "system" fn create_key(
        root: HKEY,
        path: *const u16,
        _: u32,
        _: *const u16,
        _: u32,
        rights: u32,
        _: *const SECURITY_ATTRIBUTES,
        out: *mut HKEY,
        _: *mut u32,
    ) -> u32 {
        if root != HKEY_CURRENT_USER || DENY_CREATE.with(Cell::get) {
            return FAILED;
        }
        // SAFETY: create 接收活跃的 NUL 结尾路径。
        let path = unsafe { read_wide(path) };
        match SIM_REGISTRY.with(|registry| registry.create(&path)) {
            Ok(path) => {
                // SAFETY: out 指向调用者的 HKEY 栈变量。
                unsafe { out.write(issue_key(path, rights)) };
                ERROR_SUCCESS
            }
            Err(error) => error,
        }
    }

    unsafe extern "system" fn query_value(
        key: HKEY,
        name: *const u16,
        _: *const u32,
        kind: *mut u32,
        target: *mut u8,
        size: *mut u32,
    ) -> u32 {
        let Some(key) = OPEN_KEYS.with(|keys| keys.borrow().get(&key).cloned()) else {
            return FAILED;
        };
        // SAFETY: query 始终传递活跃的 NUL 结尾值名。
        if key.rights & KEY_QUERY_VALUE == 0 || unsafe { read_wide(name) } != VALUE {
            return FAILED;
        }
        let target = (!target.is_null()).then(|| {
            // SAFETY: size 是可写缓冲实际容量，且 target 非空。
            let capacity = unsafe { size.read() } as usize;
            // SAFETY: 调用者在查询期间独占整个缓冲。
            unsafe { std::slice::from_raw_parts_mut(target, capacity) }
        });
        let (status, value_type, bytes) =
            SIM_REGISTRY.with(|registry| registry.query(&key.path, target));
        // SAFETY: kind、size 都指向调用者的栈变量。
        unsafe { kind.write(value_type) };
        // SAFETY: 同上；数据查询在本次写入前已完成。
        unsafe { size.write(bytes) };
        status
    }

    unsafe extern "system" fn write_value(
        key: HKEY,
        name: *const u16,
        _: u32,
        kind: u32,
        data: *const u8,
        size: u32,
    ) -> u32 {
        let Some(key) = OPEN_KEYS.with(|keys| keys.borrow().get(&key).cloned()) else {
            return FAILED;
        };
        // SAFETY: 值名为活跃的 NUL 结尾宽字符串。
        if key.rights & KEY_SET_VALUE == 0 || unsafe { read_wide(name) } != VALUE {
            return FAILED;
        }
        // SAFETY: data 为本次写入提供 size 字节的存活数据。
        let data = unsafe { std::slice::from_raw_parts(data, size as usize) };
        SIM_REGISTRY.with(|registry| registry.put(&key.path, kind, data.to_vec()));
        ERROR_SUCCESS
    }

    unsafe extern "system" fn delete_value(key: HKEY, name: *const u16) -> u32 {
        let Some(key) = OPEN_KEYS.with(|keys| keys.borrow().get(&key).cloned()) else {
            return FAILED;
        };
        // SAFETY: 值名为活跃的 NUL 结尾宽字符串。
        if key.rights & KEY_SET_VALUE == 0 || unsafe { read_wide(name) } != VALUE {
            return FAILED;
        }
        SIM_REGISTRY.with(|registry| registry.delete(&key.path))
    }

    unsafe extern "system" fn close_key(key: HKEY) -> u32 {
        OPEN_KEYS.with(|keys| {
            if keys.borrow_mut().remove(&key).is_some() {
                ERROR_SUCCESS
            } else {
                FAILED
            }
        })
    }

    const REGISTRY: RegistryApi = RegistryApi {
        open: open_key,
        create: create_key,
        query: query_value,
        set: write_value,
        delete: delete_value,
        close: close_key,
    };

    #[derive(Clone, Copy)]
    enum OnWrite {
        DenyReadback,
        ForeignCommand(&'static str),
        DenyRollback,
    }

    #[derive(Default)]
    struct MemoryRegistry {
        values: RefCell<Values>,
        open_failure: Option<u32>,
        metadata_failure: Option<u32>,
        data_failure: Option<u32>,
        data_kind_after_metadata: Option<u32>,
        create_failure: Option<u32>,
        write_failure: Option<u32>,
        delete_failure: Option<u32>,
        on_write: Cell<Option<OnWrite>>,
        deny_next_run_read: Cell<bool>,
        deny_next_write: Cell<bool>,
    }

    impl MemoryRegistry {
        fn put(&self, path: &str, kind: u32, bytes: Vec<u8>) {
            let _ = self
                .values
                .borrow_mut()
                .insert(path.into(), Some((kind, bytes)));
        }

        fn run_command(&self, command: &str) {
            self.put(
                RUN_KEY,
                REG_SZ,
                protocol::wide(command)
                    .into_iter()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            );
        }

        fn approve(&self, state: u8) {
            let mut data = vec![0; 12];
            data[0] = state;
            self.put(APPROVAL_KEY, REG_BINARY, data);
        }

        fn value(&self) -> Result<AutostartValue, String> {
            registry_value(self, RUN_KEY, Path::new(BACKGROUND))
        }

        fn update(&self, enable: bool) -> Result<(), String> {
            update_value(self, RUN_KEY, Path::new(BACKGROUND), enable)
        }
    }

    impl Registry for MemoryRegistry {
        type Key = String;

        fn open(&self, path: &str, _: u32) -> Result<Self::Key, u32> {
            if let Some(status) = self.open_failure {
                return Err(status);
            }
            self.values
                .borrow()
                .contains_key(path)
                .then(|| path.into())
                .ok_or(ERROR_FILE_NOT_FOUND)
        }

        fn create(&self, path: &str) -> Result<Self::Key, u32> {
            if let Some(status) = self.create_failure {
                return Err(status);
            }
            self.values.borrow_mut().entry(path.into()).or_default();
            Ok(path.into())
        }

        fn query(&self, key: &Self::Key, data: Option<&mut [u8]>) -> (u32, u32, u32) {
            if key == RUN_KEY && data.is_none() && self.deny_next_run_read.replace(false) {
                return (FAILED, 0, 0);
            }
            let failure = if data.is_some() {
                self.data_failure
            } else {
                self.metadata_failure
            };
            if let Some(status) = failure {
                return (status, 0, 0);
            }
            let entries = self.values.borrow();
            let Some((kind, bytes)) = entries[key].as_ref() else {
                return (ERROR_FILE_NOT_FOUND, 0, 0);
            };
            let size = bytes.len() as u32;
            if let Some(target) = data {
                if target.len() < bytes.len() {
                    return (ERROR_MORE_DATA, *kind, size);
                }
                target[..bytes.len()].copy_from_slice(bytes);
                return (
                    ERROR_SUCCESS,
                    self.data_kind_after_metadata.unwrap_or(*kind),
                    size,
                );
            }
            (ERROR_SUCCESS, *kind, size)
        }

        fn set(&self, key: &Self::Key, value: &[u16], length: u32) -> u32 {
            if self.deny_next_write.replace(false) {
                return FAILED;
            }
            if let Some(status) = self.write_failure {
                return status;
            }
            let mut bytes: Vec<_> = value.iter().flat_map(|unit| unit.to_le_bytes()).collect();
            bytes.truncate(length as usize);
            self.put(key, REG_SZ, bytes);
            match self.on_write.take() {
                Some(OnWrite::DenyReadback) => self.deny_next_run_read.set(true),
                Some(OnWrite::ForeignCommand(command)) => self.run_command(command),
                Some(OnWrite::DenyRollback) => {
                    self.deny_next_run_read.set(true);
                    self.deny_next_write.set(true);
                }
                None => {}
            }
            ERROR_SUCCESS
        }

        fn delete(&self, key: &Self::Key) -> u32 {
            if let Some(status) = self.delete_failure {
                return status;
            }
            if self
                .values
                .borrow_mut()
                .get_mut(key)
                .and_then(Option::take)
                .is_some()
            {
                ERROR_SUCCESS
            } else {
                ERROR_FILE_NOT_FOUND
            }
        }
    }

    fn maintenance(
        registry: &impl Registry,
        mode: install::Mode,
        previous_dir: &str,
        current: &str,
    ) -> Result<install::Outcome, install::Failure> {
        install::apply(
            registry,
            &install::Request {
                mode,
                root: Path::new(INSTALL),
                previous: (!matches!(mode, install::Mode::Fresh)).then_some(install::PreviousInstall {
                    root: Path::new(INSTALL),
                    dir: Path::new(previous_dir),
                }),
                run_key: RUN_KEY,
                approval_key: APPROVAL_KEY,
            },
            Path::new(current),
        )
    }

    #[test]
    fn only_a_fresh_install_defaults_a_missing_login_entry_to_on() {
        let run = |mode: &'static str| {
            install::run(
                [mode, INSTALL, INSTALL, "install-483"].into_iter()
                    .chain((mode == "upgrade").then_some(INSTALL))
                    .map(str::to_owned),
                &REGISTRY,
                || Ok(BACKGROUND.into()),
            )
        };
        assert_eq!(run("upgrade"), 0);
        assert_eq!(
            registry_value(&REGISTRY, RUN_KEY, Path::new(BACKGROUND)),
            Ok(AutostartValue::Absent)
        );
        assert_eq!(run("fresh"), 0);
        assert_eq!(
            registry_value(&REGISTRY, RUN_KEY, Path::new(BACKGROUND)),
            Ok(AutostartValue::Current)
        );
        assert_eq!(run("upgrade"), 0);
        assert_eq!(registry_value(&REGISTRY, RUN_KEY, Path::new(BACKGROUND)), Ok(AutostartValue::Current));
    }

    #[test]
    fn migration_within_the_same_directory_keeps_the_exact_windows_veto() {
        use install::{Mode, Outcome};
        let registry = MemoryRegistry::default();
        registry.run_command(&format!("\"{LEGACY_BACKGROUND}\" --service--autostart"));
        let approval = vec![7, 0, 0, 0, 147, 234, 82, 35, 194, 199, 220, 1];
        registry.put(APPROVAL_KEY, REG_BINARY, approval.clone());

        assert_eq!(
            maintenance(&registry, Mode::Upgrade, INSTALL, BACKGROUND),
            Ok(Outcome::Registered { changed: true, windows_disabled: true })
        );
        assert_eq!(
            registry_value(&registry, RUN_KEY, Path::new(BACKGROUND)),
            Ok(AutostartValue::SystemDisabled)
        );
        assert_eq!(
            registry.values.borrow()[APPROVAL_KEY],
            Some((REG_BINARY, approval.clone()))
        );
        assert_eq!(
            maintenance(&registry, Mode::Uninstall, INSTALL, BACKGROUND),
            Ok(Outcome::Removed)
        );
        assert_eq!(read_autostart_value(&registry, RUN_KEY), Ok(StoredAutostartValue::Absent));
        assert_eq!(registry.values.borrow()[APPROVAL_KEY], None);
        assert_eq!(
            maintenance(&registry, Mode::Fresh, INSTALL, BACKGROUND),
            Ok(Outcome::Registered { changed: true, windows_disabled: false })
        );
        assert_eq!(registry.value(), Ok(AutostartValue::Current));
    }

    #[test]
    fn uninstall_cannot_clear_approval_without_proving_run_ownership() {
        use install::{Mode, Outcome};
        let registry = MemoryRegistry::default();
        registry.approve(3);
        assert_eq!(maintenance(&registry, Mode::Uninstall, INSTALL, BACKGROUND), Ok(Outcome::Absent));
        registry.put(RUN_KEY, REG_BINARY, vec![1]);
        assert!(maintenance(&registry, Mode::CheckUninstall, INSTALL, BACKGROUND).is_err());
        assert!(maintenance(&registry, Mode::Uninstall, INSTALL, BACKGROUND).is_err());
        registry.run_command(r#""D:\Other\JchTools.Background.exe" --service--autostart"#);
        assert_eq!(maintenance(&registry, Mode::Uninstall, INSTALL, BACKGROUND), Ok(Outcome::Conflict));
        assert!(read_system_approval(&registry, APPROVAL_KEY).unwrap());
    }

    #[test]
    fn only_the_registered_numbered_directory_can_migrate_to_the_new_image() {
        use install::{Mode, Outcome};
        let registry = MemoryRegistry::default();
        let previous = r"C:\Program Files\秒启\秒启工具箱-update-123";
        let current = r"C:\Program Files\秒启\JchTools-update-456\JchTools.Background.exe";
        let old_command = format!(r#""{previous}\snap-ocr-worker.exe" --service--autostart"#);
        registry.run_command(&old_command);
        assert_eq!(maintenance(&registry, Mode::Upgrade, INSTALL, current), Ok(Outcome::Conflict));
        assert_eq!(
            read_autostart_value(&registry, RUN_KEY),
            Ok(StoredAutostartValue::Command(old_command))
        );
        assert_eq!(
            maintenance(&registry, Mode::Upgrade, previous, current),
            Ok(Outcome::Registered { changed: true, windows_disabled: false })
        );
        assert_eq!(registry_value(&registry, RUN_KEY, Path::new(current)), Ok(AutostartValue::Current));
        assert_eq!(registry_value(&registry, RUN_KEY, Path::new(BACKGROUND)), Ok(AutostartValue::Other));
    }

    #[test]
    fn a_numbered_install_can_migrate_the_legacy_root_target_but_not_a_new_root_copy() {
        use install::{Mode, Outcome};
        let registry = MemoryRegistry::default();
        let previous = r"C:\Program Files\秒启\秒启工具箱-update-123";
        let current = r"C:\Program Files\秒启\秒启工具箱-update-123\JchTools.Background.exe";
        let root_copy = format!("\"{BACKGROUND}\" --service--autostart");
        registry.run_command(&root_copy);
        assert_eq!(
            maintenance(&registry, Mode::Upgrade, previous, current),
            Ok(Outcome::Conflict)
        );
        assert_eq!(
            read_autostart_value(&registry, RUN_KEY),
            Ok(StoredAutostartValue::Command(root_copy))
        );

        registry.run_command(&format!("\"{LEGACY_BACKGROUND}\" --service--autostart"));
        registry.approve(3);
        assert_eq!(
            maintenance(&registry, Mode::Upgrade, previous, current),
            Ok(Outcome::Registered {
                changed: true,
                windows_disabled: true,
            })
        );
        assert_eq!(
            registry_value(&registry, RUN_KEY, Path::new(current)),
            Ok(AutostartValue::SystemDisabled)
        );
    }

    #[test]
    fn relocated_uninstall_checks_and_removes_only_the_registered_login_targets() {
        let registry = MemoryRegistry::default();
        let current = r"D:\Fallback\JchTools-update-456\JchTools.Background.exe";
        let old = r"C:\Program Files\秒启\JchTools-update-123";
        let run = |mode: &str| {
            install::run(
                [mode, r"D:\Fallback", old, "uninstall-456", INSTALL]
                    .into_iter()
                    .map(str::to_owned),
                &registry,
                || Ok(current.into()),
            )
        };
        for (target, owned) in [
            (current, true),
            (r"C:\Program Files\秒启\JchTools-update-123\JchTools.Background.exe", true),
            (LEGACY_BACKGROUND, true),
            (r"C:\Program Files\秒启\JchTools-update-124\JchTools.Background.exe", false),
            (r"D:\Fallback\snap-ocr-worker.exe", false),
        ] {
            let command = login_command(Path::new(target));
            registry.run_command(&command);
            registry.approve(7);
            let original = registry.values.borrow().clone();
            let expected = if owned { 0 } else { 3 };
            assert_eq!(run("check-uninstall"), expected);
            assert_eq!(*registry.values.borrow(), original);
            assert_eq!(run("uninstall"), expected);
            if owned {
                assert_eq!(read_autostart_value(&registry, RUN_KEY), Ok(StoredAutostartValue::Absent));
                assert_eq!(registry.values.borrow()[APPROVAL_KEY], None);
            } else {
                assert_eq!(*registry.values.borrow(), original);
            }
        }
    }

    #[test]
    fn relocating_an_install_preserves_the_windows_veto_and_other_copies() {
        let registry = MemoryRegistry::default();
        let old_dir = r"C:\Program Files\秒启\秒启工具箱-update-123";
        let new_root = r"D:\Fallback";
        let current = r"D:\Fallback\JchTools-update-456\JchTools.Background.exe";
        let run = |previous: &str, previous_root: &str| {
            install::run(
                ["upgrade", new_root, previous, "upgrade-456", previous_root]
                    .into_iter()
                    .map(str::to_owned),
                &registry,
                || Ok(current.into()),
            )
        };
        let approval = vec![7, 0, 0, 0, 147, 234, 82, 35, 194, 199, 220, 1];
        registry.put(APPROVAL_KEY, REG_BINARY, approval.clone());
        assert_eq!(run(old_dir, INSTALL), 0);
        assert_eq!(read_autostart_value(&registry, RUN_KEY), Ok(StoredAutostartValue::Absent));

        for foreign in [
            r"D:\Fallback\snap-ocr-worker.exe",
            r"C:\Program Files\秒启\JchTools.Background.exe",
            r"C:\Program Files\秒启\JchTools-update-124\JchTools.Background.exe",
        ] {
            let original = login_command(Path::new(foreign));
            registry.run_command(&original);
            assert_eq!(run(old_dir, INSTALL), 3);
            assert_eq!(
                read_autostart_value(&registry, RUN_KEY),
                Ok(StoredAutostartValue::Command(original))
            );
        }

        let old_host = login_command(&Path::new(old_dir).join("JchTools.Background.exe"));
        registry.run_command(&old_host);
        assert_eq!(run(old_dir, new_root), 1, "旧程序目录不属于提供的旧根");
        assert_eq!(run(old_dir, "-"), 2, "不能省略旧根却声明有已核实的旧目录");
        assert_eq!(run("-", "-"), 3, "未核实的来源不能接管已存在的启动项");
        assert_eq!(
            read_autostart_value(&registry, RUN_KEY),
            Ok(StoredAutostartValue::Command(old_host.clone()))
        );

        for (source, original) in [
            (old_dir, old_host),
            (old_dir, login_command(Path::new(LEGACY_BACKGROUND))),
            (INSTALL, login_command(Path::new(BACKGROUND))),
        ] {
            registry.run_command(&original);
            assert_eq!(run(source, INSTALL), 0);
            assert_eq!(
                read_autostart_value(&registry, RUN_KEY),
                Ok(StoredAutostartValue::Command(login_command(Path::new(current))))
            );
            assert_eq!(registry.values.borrow()[APPROVAL_KEY], Some((REG_BINARY, approval.clone())));
        }
    }

    #[test]
    fn an_unrelated_current_image_cannot_register_for_another_install_root() {
        let registry = MemoryRegistry::default();
        let (stage, _) = maintenance(
            &registry,
            install::Mode::Fresh,
            INSTALL,
            r"D:\Other\JchTools.Background.exe",
        )
        .unwrap_err();
        assert_eq!(stage, "ownership");
        assert_eq!(read_autostart_value(&registry, RUN_KEY), Ok(StoredAutostartValue::Absent));
    }

    #[test]
    fn review_install_uses_only_its_exact_key_pair_and_never_adopts_production_keys() {
        let registry = MemoryRegistry::default();
        let isolated = r"Software\JchTools-Review-{B6DCE7F9-E63C-4716-9670-54E87A9F7CC0}";
        let isolated_approval = format!("{isolated}\\StartupApproved");
        let run = |key: &str, approval: &str| {
            install::run(
                ["fresh", INSTALL, INSTALL, "install-484", key, approval]
                    .into_iter()
                    .map(str::to_owned),
                &registry,
                || Ok(BACKGROUND.into()),
            )
        };
        let foreign = r#""D:\Other\JchTools.Background.exe" --service--autostart"#;
        registry.run_command(foreign);
        assert_eq!(run(isolated, APPROVAL_KEY), 2);
        assert_eq!(read_autostart_value(&registry, isolated), Ok(StoredAutostartValue::Absent));
        assert_eq!(run(r"Software\JchTools-Review-x\Subkey", r"Software\JchTools-Review-x\Subkey\StartupApproved"), 2);
        assert_eq!(run(isolated, &isolated_approval), 0);
        assert_eq!(registry_value(&registry, isolated, Path::new(BACKGROUND)), Ok(AutostartValue::Current));
        assert_eq!(
            read_autostart_value(&registry, RUN_KEY),
            Ok(StoredAutostartValue::Command(foreign.into()))
        );
        assert_eq!(run(RUN_KEY, APPROVAL_KEY), 3);
    }

    #[test]
    fn foreign_or_ambiguous_run_values_are_not_adopted_even_on_fresh_install() {
        use install::{Mode, Outcome};
        let registry = MemoryRegistry::default();
        for original in [
            r#""D:\Other\JchTools.Background.exe" --service--autostart"#,
            r#""C:\Program Files\秒启\snap-ocr-worker.exe" --other-mode"#,
            "无法确定归属的命令",
        ] {
            registry.run_command(original);
            for mode in [Mode::Fresh, Mode::Upgrade, Mode::CheckUninstall, Mode::Uninstall] {
                let result = maintenance(&registry, mode, INSTALL, BACKGROUND);
                if matches!(mode, Mode::CheckUninstall | Mode::Uninstall) && !original.contains("D:\\Other") {
                    assert!(matches!(result, Err(("ownership", _))));
                } else {
                    assert_eq!(result, Ok(Outcome::Conflict));
                }
                assert_eq!(
                    read_autostart_value(&registry, RUN_KEY),
                    Ok(StoredAutostartValue::Command(original.into()))
                );
            }
        }
    }

    #[test]
    fn unknown_system_approval_does_not_replace_the_original_login_command() {
        let registry = MemoryRegistry::default();
        let original = format!("\"{LEGACY_BACKGROUND}\" --service--autostart");
        registry.run_command(&original);
        registry.approve(9);
        let (stage, _) = maintenance(&registry, install::Mode::Upgrade, INSTALL, BACKGROUND).unwrap_err();
        assert_eq!(stage, "approval");
        assert_eq!(read_autostart_value(&registry, RUN_KEY), Ok(StoredAutostartValue::Command(original)));
    }

    #[test]
    fn failed_install_readback_restores_the_owned_login_command_and_keeps_the_veto() {
        let (_, trace) = crate::service::tray::observed_trace::observe(|| {
            let registry = MemoryRegistry::default();
            let original = format!("\"{LEGACY_BACKGROUND}\" --service--autostart");
            registry.run_command(&original);
            registry.approve(3);
            registry.on_write.set(Some(OnWrite::DenyReadback));

            let (stage, _) = maintenance(&registry, install::Mode::Upgrade, INSTALL, BACKGROUND).unwrap_err();
            assert_eq!(stage, "readback");
            assert_eq!(read_autostart_value(&registry, RUN_KEY), Ok(StoredAutostartValue::Command(original)));
            assert_eq!(registry_value(&registry, RUN_KEY, Path::new(LEGACY_BACKGROUND)), Ok(AutostartValue::SystemDisabled));
            assert_eq!(registry_value(&registry, RUN_KEY, Path::new(BACKGROUND)), Ok(AutostartValue::Other));

            // 重试使用尚有效的原版，不把前次写入未获核实当作升级已成功。
            assert_eq!(
                maintenance(&registry, install::Mode::Upgrade, INSTALL, BACKGROUND),
                Ok(install::Outcome::Registered { changed: true, windows_disabled: true })
            );
        });
        assert!(trace.iter().any(|event| {
            event.field("event") == Some("install_autostart_rollback")
                && event.field("outcome") == Some("restored")
        }));
    }

    #[test]
    fn the_installer_gets_failure_when_the_original_entry_cannot_be_restored() {
        let (code, trace) = crate::service::tray::observed_trace::observe(|| {
            let registry = MemoryRegistry::default();
            registry.run_command(&format!("\"{LEGACY_BACKGROUND}\" --service--autostart"));
            registry.approve(7);
            registry.on_write.set(Some(OnWrite::DenyRollback));
            let exit = install::run(
                ["upgrade", INSTALL, INSTALL, "upgrade-42", INSTALL]
                    .into_iter()
                    .map(str::to_owned),
                &registry,
                || Ok(BACKGROUND.into()),
            );
            assert_eq!(
                registry_value(&registry, RUN_KEY, Path::new(BACKGROUND)),
                Ok(AutostartValue::SystemDisabled)
            );
            exit
        });
        assert_eq!(code, 1);
        assert!(trace.iter().any(|event| {
            event.field("event") == Some("install_autostart_rollback_failed")
                && event.field("stage") == Some("rollback")
        }));
    }

    #[test]
    fn a_failed_fresh_install_does_not_leave_a_run_command_pointing_at_its_payload() {
        let registry = MemoryRegistry::default();
        registry.on_write.set(Some(OnWrite::DenyReadback));
        registry.approve(7);
        let (stage, _) = maintenance(&registry, install::Mode::Fresh, INSTALL, BACKGROUND).unwrap_err();
        assert_eq!(stage, "readback");
        assert_eq!(
            read_autostart_value(&registry, RUN_KEY),
            Ok(StoredAutostartValue::Absent)
        );
        assert_eq!(is_system_disabled(&registry, RUN_KEY), Ok(true));
    }

    #[test]
    fn failed_readback_does_not_roll_back_over_a_concurrent_foreign_write() {
        let registry = MemoryRegistry::default();
        let foreign = r#""D:\Other\JchTools.Background.exe" --service--autostart"#;
        registry.run_command(&format!("\"{LEGACY_BACKGROUND}\" --service--autostart"));
        registry.on_write.set(Some(OnWrite::ForeignCommand(foreign)));
        let (stage, _) = maintenance(&registry, install::Mode::Upgrade, INSTALL, BACKGROUND).unwrap_err();
        assert_eq!(stage, "readback");
        assert_eq!(
            read_autostart_value(&registry, RUN_KEY),
            Ok(StoredAutostartValue::Command(foreign.into()))
        );
    }

    #[test]
    fn isolation_uses_its_own_run_entries_and_rejects_bad_configuration_before_writing() {
        let path = |root: &'static str| registry_path_for(true, || Some(root.into()));
        let update = |root, enabled| {
            set_at_path(
                || path(root),
                |path, enabled| update_for_exe(&REGISTRY, path, Ok(BACKGROUND.into()), enabled),
                enabled,
            )
        };
        let status = |root| autostart_value_for(&REGISTRY, Ok(BACKGROUND.into()), || path(root));

        assert_eq!(update(r"C:\test-assets\ocr-a", true), Ok(()));
        assert_eq!(status(r"C:\test-assets\ocr-a"), Ok(AutostartValue::Current));
        assert_eq!(status(r"C:\test-assets\ocr-b"), Ok(AutostartValue::Absent));
        assert!(update(r"relative\assets", true)
            .unwrap_err()
            .contains("绝对路径"));
        assert!(status(r"relative\assets").unwrap_err().contains("绝对路径"));
        assert_eq!(
            autostart_value_for(&REGISTRY, Ok(BACKGROUND.into()), || registry_path_for(
                false,
                || Some("relative".into())
            )),
            Ok(AutostartValue::Absent),
            "隔离配置不能改写日常登录启动项"
        );
        assert_eq!(update(r"C:\test-assets\ocr-a", false), Ok(()));
        assert_eq!(status(r"C:\test-assets\ocr-a"), Ok(AutostartValue::Absent));
    }

    #[test]
    fn disabled_or_unwritable_login_startup_never_appears_enabled() {
        let path = || Ok(RUN_KEY.into());
        DENY_CREATE.with(|deny| deny.set(true));
        assert_eq!(
            set_at_path(
                path,
                |path, enabled| update_for_exe(&REGISTRY, path, Ok(BACKGROUND.into()), enabled),
                true
            ),
            Err("无法打开当前用户开机启动项".into())
        );
        assert!(SIM_REGISTRY.with(|registry| registry.values.borrow().is_empty()));
        let missing =
            autostart_value_for(&REGISTRY, Err(std::io::ErrorKind::NotFound.into()), path);
        assert_eq!(missing.as_ref().unwrap_err(), "无法定位截图服务程序");
        assert!(!enabled_state(missing));
    }

    #[test]
    fn run_entry_and_approval_survive_native_encoding_and_handle_lifetimes() {
        let run_state = || registry_value(&REGISTRY, RUN_KEY, Path::new(BACKGROUND));
        let update = |enable| update_for_exe(&REGISTRY, RUN_KEY, Ok(BACKGROUND.into()), enable);
        assert!(!enabled_state(run_state()));
        assert_eq!(update(true), Ok(()));
        assert!(enabled_state(run_state()));
        assert_eq!(
            read_autostart_value(&REGISTRY, RUN_KEY),
            Ok(StoredAutostartValue::Command(format!(
                "\"{BACKGROUND}\" --service--autostart"
            )))
        );
        SIM_REGISTRY.with(|registry| registry.approve(3));
        assert!(!enabled_state(run_state()));
        assert_eq!(update(true), Ok(()));
        assert!(enabled_state(run_state()));
        assert_eq!(update(false), Ok(()));
        assert_eq!(run_state(), Ok(AutostartValue::Absent));
        OPEN_KEYS.with(|open| assert!(open.borrow().is_empty(), "不能泄漏注册表访问句柄"));
    }

    #[test]
    fn missing_executable_never_creates_or_removes_startup_entry() {
        SIM_REGISTRY
            .with(|registry| registry.run_command(&format!("\"{BACKGROUND}\" --service--autostart")));
        for enable in [true, false] {
            assert_eq!(
                update_for_exe(
                    &REGISTRY,
                    RUN_KEY,
                    Err(std::io::ErrorKind::NotFound.into()),
                    enable
                ),
                Err("无法定位截图服务程序".into())
            );
        }
        assert!(enabled_state(registry_value(
            &REGISTRY,
            RUN_KEY,
            Path::new(BACKGROUND)
        )));
        OPEN_KEYS.with(|open| assert!(open.borrow().is_empty()));
    }

    #[test]
    fn enabling_and_disabling_round_trips_unicode_path_and_clears_windows_veto() {
        let registry = MemoryRegistry::default();
        assert_eq!(registry.value(), Ok(AutostartValue::Absent));
        registry.approve(7);
        assert_eq!(registry.update(true), Ok(()));
        assert_eq!(registry.value(), Ok(AutostartValue::Current));

        for state in [2, 6] {
            registry.approve(state);
            assert_eq!(registry.value(), Ok(AutostartValue::Current));
        }
        for state in [3, 7] {
            registry.approve(state);
            assert_eq!(registry.value(), Ok(AutostartValue::SystemDisabled));
            assert_eq!(registry.update(true), Ok(()));
            assert_eq!(registry.value(), Ok(AutostartValue::Current));
        }
        assert_eq!(registry.update(true), Ok(()));
        assert_eq!(registry.update(false), Ok(()));
        assert_eq!(registry.update(false), Ok(()));
        assert_eq!(registry.value(), Ok(AutostartValue::Absent));
    }

    #[test]
    fn failed_enable_keeps_windows_veto_until_a_retry_can_finish() {
        let mut registry = MemoryRegistry {
            write_failure: Some(FAILED),
            ..MemoryRegistry::default()
        };
        registry.run_command("原启动命令已损坏");
        registry.approve(7);
        assert_eq!(registry.update(true), Err("开机启动设置更新失败".into()));
        assert_eq!(
            read_autostart_value(&registry, RUN_KEY),
            Ok(StoredAutostartValue::Command("原启动命令已损坏".into()))
        );
        assert_eq!(is_system_disabled(&registry, RUN_KEY), Ok(true));

        registry.write_failure = None;
        registry.delete_failure = Some(FAILED);
        assert_eq!(
            registry.update(true),
            Err(format!("无法清理 Windows 登录启动审批（delete，Windows 代码 {FAILED}）"))
        );
        assert_eq!(registry.value(), Ok(AutostartValue::SystemDisabled));

        registry.delete_failure = None;
        registry.write_failure = Some(FAILED);
        assert_eq!(registry.update(true), Ok(()));
        assert_eq!(registry.value(), Ok(AutostartValue::Current));
    }

    #[test]
    fn other_installation_is_never_replaced_but_damaged_entries_can_be_removed() {
        let registry = MemoryRegistry::default();
        let other = r#""C:\other\worker.exe" --service--autostart"#;
        registry.run_command(other);
        for enable in [true, false] {
            assert!(registry.update(enable).unwrap_err().contains("其他副本"));
            assert_eq!(
                read_autostart_value(&registry, RUN_KEY),
                Ok(StoredAutostartValue::Command(other.into()))
            );
        }
        registry.run_command("损坏启动命令");
        assert_eq!(registry.value(), Ok(AutostartValue::Corrupt));
        assert_eq!(registry.update(false), Ok(()));
        assert_eq!(registry.value(), Ok(AutostartValue::Absent));
        for (kind, size) in [(REG_BINARY, 12), (REG_SZ, 32769)] {
            registry.put(RUN_KEY, kind, vec![0; size]);
            assert_eq!(registry.value(), Ok(AutostartValue::Corrupt));
        }
    }

    #[test]
    fn unrecognized_windows_approval_cannot_report_autostart_as_on() {
        let registry = MemoryRegistry::default();
        assert_eq!(registry.update(true), Ok(()));
        for (kind, size, state) in [
            (REG_BINARY, 12, 9),
            (REG_SZ, 12, 2),
            (REG_BINARY, 11, 2),
            (REG_BINARY, 13, 2),
        ] {
            registry.put(APPROVAL_KEY, kind, vec![state; size]);
            assert!(registry.value().unwrap_err().contains("无法识别"));
            assert!(registry.update(true).unwrap_err().contains("无法识别"));
        }
    }

    #[test]
    fn denied_startup_approval_read_is_not_treated_as_missing_approval() {
        let registry = MemoryRegistry {
            open_failure: Some(FAILED),
            ..MemoryRegistry::default()
        };
        assert_eq!(
            is_system_disabled(&registry, RUN_KEY),
            Err("无法读取 Windows 登录启动状态".into())
        );
        let registry = MemoryRegistry {
            data_failure: Some(FAILED),
            ..MemoryRegistry::default()
        };
        registry.approve(7);
        assert_eq!(
            is_system_disabled(&registry, RUN_KEY),
            Err("无法读取 Windows 登录启动状态".into())
        );
        assert_eq!(
            clear_system_approval(&registry, r"Software\JchTools\Tests\Missing"),
            Ok(()),
            "Windows 已删除批准项时，重新开启仍应成功"
        );
    }

    #[test]
    fn live_registry_change_preserves_other_command_and_reports_owned_write() {
        let (_, trace) = crate::service::tray::observed_trace::observe(|| {
            let registry = MemoryRegistry::default();
            let foreign = r#""C:\old-install\worker.exe" --service--autostart"#;
            registry.run_command(foreign);
            assert_eq!(registry.value(), Ok(AutostartValue::Other));
            assert!(registry.update(false).unwrap_err().contains("其他副本"));
            assert_eq!(
                read_autostart_value(&registry, RUN_KEY),
                Ok(StoredAutostartValue::Command(foreign.into()))
            );
            registry.run_command("invalid command");
            assert_eq!(registry.update(true), Ok(()));
            assert_eq!(registry.value(), Ok(AutostartValue::Current));
        });

        let read = trace
            .iter()
            .find(|entry| {
                entry.field("event") == Some("registry_read_completed")
                    && entry.field("path") == Some(r"C:\old-install\worker.exe")
            })
            .unwrap();
        assert_eq!(read.field("outcome"), Some("success"));
        assert!(trace.iter().any(
            |entry| entry.field("event") == Some("registry_read_completed")
                && entry.field("stage") == Some("data")
                && entry.field("outcome") == Some("invalid")
        ));
        let updates: Vec<_> = trace
            .iter()
            .filter(|entry| entry.field("event") == Some("registry_update_completed"))
            .collect();
        assert_eq!(updates.len(), 1, "不能改写其他安装的启动项");
        assert_eq!(updates[0].field("stage"), Some("write"));
        assert_eq!(updates[0].field("verified"), Some("false"));
    }

    #[test]
    fn a_reg_sz_with_data_after_the_command_terminator_cannot_be_claimed_for_migration() {
        let registry = MemoryRegistry::default();
        let bad = format!("\"{LEGACY_BACKGROUND}\" --service--autostart\0unexpected");
        registry.run_command(&bad);
        let prior = registry.values.borrow()[RUN_KEY].clone();
        assert_eq!(
            maintenance(&registry, install::Mode::Upgrade, INSTALL, BACKGROUND),
            Ok(install::Outcome::Conflict)
        );
        assert_eq!(registry.values.borrow()[RUN_KEY], prior);
    }

    #[test]
    fn run_value_replaced_by_binary_during_read_is_not_a_working_login_command() {
        let registry = MemoryRegistry {
            data_kind_after_metadata: Some(REG_BINARY),
            ..MemoryRegistry::default()
        };
        registry.run_command(&format!("\"{BACKGROUND}\" --service--autostart"));
        assert_eq!(registry.value(), Ok(AutostartValue::Corrupt));
        assert!(
            !enabled_state(registry.value()),
            "二次查询已不是 REG_SZ，不能显示登录启动已启用"
        );
    }

    #[test]
    fn registry_failures_are_not_misreported_as_absent_or_success() {
        let registry = MemoryRegistry {
            open_failure: Some(FAILED),
            ..MemoryRegistry::default()
        };
        assert_eq!(registry.value().unwrap_err(), "无法读取当前用户开机启动项");
        let registry = MemoryRegistry {
            metadata_failure: Some(FAILED),
            ..MemoryRegistry::default()
        };
        registry.run_command("损坏");
        assert_eq!(registry.value().unwrap_err(), "开机启动项类型无效");
        let registry = MemoryRegistry {
            data_failure: Some(ERROR_MORE_DATA),
            ..MemoryRegistry::default()
        };
        registry.run_command("并发修改");
        assert_eq!(registry.value().unwrap_err(), "无法读取当前用户开机启动项");

        let registry = MemoryRegistry {
            create_failure: Some(FAILED),
            ..MemoryRegistry::default()
        };
        assert_eq!(
            registry.update(true).unwrap_err(),
            "无法打开当前用户开机启动项"
        );
        let registry = MemoryRegistry {
            write_failure: Some(FAILED),
            delete_failure: Some(FAILED),
            ..MemoryRegistry::default()
        };
        assert_eq!(registry.update(true).unwrap_err(), "开机启动设置更新失败");
        registry.run_command("无法删除");
        assert_eq!(registry.update(false).unwrap_err(), "开机启动设置更新失败");
        assert_eq!(registry.value(), Ok(AutostartValue::Corrupt));
        registry.run_command(&format!("\"{BACKGROUND}\" --service--autostart"));
        registry.approve(3);
        assert_eq!(
            registry.update(true).unwrap_err(),
            format!("无法清理 Windows 登录启动审批（delete，Windows 代码 {FAILED}）")
        );
        assert_eq!(registry.value(), Ok(AutostartValue::SystemDisabled));
    }
}
