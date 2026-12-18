//! 注册表开机自启动项（HKCU Run）读写与归类（O-15 / S8-05）。

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::protocol;

use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS},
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

// 测试自启只写非 Run 子键，避免资产探测和单测更改用户登录启动项。
pub(super) fn autostart_registry_path() -> Result<String, String> {
    if cfg!(any(test, feature = "test-hooks")) {
        if let Some(root) = std::env::var_os("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT") {
            let root = PathBuf::from(root);
            if !root.is_absolute() {
                return Err("测试截图资产目录必须为绝对路径".into());
            }
            let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
            return Ok(format!(
                r"Software\JchTools\Tests\SnapOcr\{}",
                hex::encode(digest)
            ));
        }
        if cfg!(test) {
            return Ok(format!(
                r"Software\JchTools\Tests\SnapOcr\unit-{}",
                std::process::id()
            ));
        }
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

fn is_system_disabled(run_path: &str) -> Result<bool, String> {
    let path = protocol::wide(&approval_registry_path(run_path));
    let name = protocol::wide(VALUE);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: HKCU、宽字符串和输出指针在调用期间均有效。
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &raw mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if status != ERROR_SUCCESS {
        return Err("无法读取 Windows 登录启动状态".into());
    }
    let mut data = [0u8; 12];
    let mut size = data.len() as u32;
    let mut kind = 0;
    // SAFETY: data 为可写缓冲，size 以字节计；查询完成后关闭句柄。
    let status = unsafe {
        let status = RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &raw mut kind,
            data.as_mut_ptr(),
            &raw mut size,
        );
        RegCloseKey(key);
        status
    };
    match status {
        ERROR_FILE_NOT_FOUND => Ok(false),
        // Windows 使用 02/06 开启、03/07 禁用。未知格式时不要冒报开关已启用。
        ERROR_SUCCESS if kind == REG_BINARY && size == data.len() as u32 => match data[0] {
            2 | 6 => Ok(false),
            3 | 7 => Ok(true),
            _ => Err("Windows 登录启动状态无法识别".into()),
        },
        ERROR_SUCCESS | ERROR_MORE_DATA => Err("Windows 登录启动状态无法识别".into()),
        _ => Err("无法读取 Windows 登录启动状态".into()),
    }
}

fn clear_system_approval(run_path: &str) -> Result<(), String> {
    let path = protocol::wide(&approval_registry_path(run_path));
    let name = protocol::wide(VALUE);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: HKCU、宽字符串和输出指针在调用期间均有效。
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            KEY_SET_VALUE,
            &raw mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if status == ERROR_SUCCESS {
        // SAFETY: key 为本函数的句柄，删除后关闭。
        let deleted = unsafe {
            let status = RegDeleteValueW(key, name.as_ptr());
            RegCloseKey(key);
            status
        };
        if matches!(deleted, ERROR_SUCCESS | ERROR_FILE_NOT_FOUND) {
            return Ok(());
        }
    }
    Err("无法重新启用 Windows 登录启动".into())
}

pub(super) fn read_autostart_value(registry_path: &str) -> Result<StoredAutostartValue, String> {
    let request_id = crate::logging::new_operation_id();
    let started = std::time::Instant::now();
    tracing::debug!(component = "snap_autostart", event = "registry_read_started", operation_id = %request_id, request_id = %request_id, attempt = 1, root = "HKCU", subkey = registry_path, value_name = VALUE, view = "default", "读取开机启动项");
    let mut key: HKEY = std::ptr::null_mut();
    let path = protocol::wide(registry_path);
    let name = protocol::wide(VALUE);
    // SAFETY: 预定义键 HKCU 与 NUL 结尾宽字符串路径；key 出参指向本栈变量，由本函数关闭。
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &raw mut key,
        )
    };
    tracing::debug!(component = "snap_autostart", event = "registry_open_result", operation_id = %request_id, request_id = %request_id, attempt = 1, status = opened, "注册表打开结果");
    if opened == ERROR_FILE_NOT_FOUND {
        tracing::debug!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "open", status = opened, outcome = "absent", elapsed_ms = started.elapsed().as_millis() as u64);
        return Ok(StoredAutostartValue::Absent);
    }
    if opened != ERROR_SUCCESS {
        tracing::warn!(component = "snap_autostart", event = "registry_read_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "open", status = opened, elapsed_ms = started.elapsed().as_millis() as u64);
        return Err("无法读取当前用户开机启动项".into());
    }
    let mut ty = 0u32;
    let mut size = 0u32;
    // SAFETY: key 为刚打开的 HKCU Run 子键句柄；类型/大小指针指向本栈变量，本次不取数据。
    let code = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &raw mut ty,
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    tracing::debug!(component = "snap_autostart", event = "registry_query_metadata", operation_id = %request_id, request_id = %request_id, attempt = 1, status = code, value_type = ty, size, "注册表值元数据");
    if code == ERROR_FILE_NOT_FOUND {
        tracing::debug!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "metadata", status = code, outcome = "absent", elapsed_ms = started.elapsed().as_millis() as u64);
        // SAFETY: key 由上文打开，本分支关闭后不再使用。
        unsafe { RegCloseKey(key) };
        return Ok(StoredAutostartValue::Absent);
    }
    if code != ERROR_SUCCESS {
        tracing::warn!(component = "snap_autostart", event = "registry_read_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "metadata", status = code, elapsed_ms = started.elapsed().as_millis() as u64);
        // SAFETY: 同上，key 仅在此关闭一次。
        unsafe { RegCloseKey(key) };
        return Err("开机启动项类型无效".into());
    }
    if ty != REG_SZ || size > 32768 {
        tracing::info!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "metadata", status = code, outcome = "invalid", value_type = ty, size, elapsed_ms = started.elapsed().as_millis() as u64);
        // O-15：已存在但类型/大小无效的值只报告损坏，读取不改写，
        // 也不阻止托盘与热键启动；真实注册表查询失败仍由上方报错。
        // SAFETY: key 由上文打开，本分支关闭后不再使用。
        unsafe { RegCloseKey(key) };
        return Ok(StoredAutostartValue::Corrupt);
    }
    let mut data = vec![0u8; size as usize];
    // SAFETY: data 按首查大小分配；写回的 size 不超过分配长度，仍以字节为单位。
    let status = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &raw mut ty,
            data.as_mut_ptr(),
            &raw mut size,
        )
    };
    // SAFETY: 第二次查询结束（无论成败）即关闭 key，与原实现一致。
    unsafe { RegCloseKey(key) };
    if status != ERROR_SUCCESS {
        tracing::warn!(component = "snap_autostart", event = "registry_read_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "data", status, elapsed_ms = started.elapsed().as_millis() as u64);
        return Err("无法读取当前用户开机启动项".into());
    }
    let units = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|unit| *unit != 0)
        .collect::<Vec<_>>();
    let command = String::from_utf16_lossy(&units);
    if let Some((path, _)) = quoted_target(&command) {
        tracing::debug!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "data", status, outcome = "success", path = %path.display(), elapsed_ms = started.elapsed().as_millis() as u64);
    } else {
        tracing::info!(component = "snap_autostart", event = "registry_read_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "data", status, outcome = "invalid", elapsed_ms = started.elapsed().as_millis() as u64);
    }
    Ok(StoredAutostartValue::Command(command))
}
pub(super) fn set_autostart(enabled: bool) -> Result<(), String> {
    set_autostart_value(&autostart_registry_path()?, enabled)
}

pub(super) fn set_autostart_value(registry_path: &str, enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|_| "无法定位截图服务程序".to_string())?;
    let previous = registry_value(registry_path, &exe)?;
    if previous == AutostartValue::Other {
        return Err("其他副本或程序已占用登录启动项；请先在原副本关闭登录启动".into());
    }
    if enabled {
        // 仅在用户主动开启自启时解除 Windows 对同一名称的禁用状态。
        match previous {
            AutostartValue::Current => return Ok(()),
            AutostartValue::SystemDisabled => return clear_system_approval(registry_path),
            _ if is_system_disabled(registry_path)? => clear_system_approval(registry_path)?,
            _ => {}
        }
    }
    let request_id = crate::logging::new_operation_id();
    let started = std::time::Instant::now();
    tracing::info!(component = "snap_autostart", event = "registry_update_started", operation_id = %request_id, request_id = %request_id, attempt = 1, root = "HKCU", subkey = registry_path, value_name = VALUE, view = "default", enabled, "更新开机启动项");
    let value = if enabled {
        let bytes = protocol::wide(&format!("\"{}\" --service--autostart", exe.display()));
        let length = bytes
            .len()
            .checked_mul(2)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "开机启动路径过长".to_string())?;
        Some((bytes, length))
    } else {
        None
    };
    let mut key: HKEY = std::ptr::null_mut();
    let path = protocol::wide(registry_path);
    let name = protocol::wide(VALUE);
    // Windows Run 项仅修改本功能的值，不动其他应用。
    // SAFETY: HKCU 预定义键与 NUL 结尾宽字符串；key 出参指向本栈变量，由本函数关闭。
    let open_status = unsafe {
        RegCreateKeyExW(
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
    if open_status != ERROR_SUCCESS {
        tracing::warn!(component = "snap_autostart", event = "registry_update_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = "open", status = open_status, elapsed_ms = started.elapsed().as_millis() as u64, "注册表打开失败");
        return Err("无法打开当前用户开机启动项".into());
    }
    let status = if let Some((bytes, length)) = value.as_ref() {
        // SAFETY: key 为刚创建/打开的句柄；bytes 为 NUL 结尾宽字符串数据，长度按字节计。
        unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                bytes.as_ptr().cast(),
                *length,
            )
        }
    } else {
        // SAFETY: key 有效；删除本功能条目，返回 2（值不存在）按成功处理。
        let code = unsafe { RegDeleteValueW(key, name.as_ptr()) };
        if code == ERROR_FILE_NOT_FOUND {
            ERROR_SUCCESS
        } else {
            code
        }
    };
    // SAFETY: 写入/删除已完成，key 关闭后不再使用。
    unsafe { RegCloseKey(key) };
    if status != ERROR_SUCCESS {
        tracing::warn!(component = "snap_autostart", event = "registry_update_failed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = if enabled { "write" } else { "delete" }, status, enabled, elapsed_ms = started.elapsed().as_millis() as u64, "注册表更新失败");
        return Err("开机启动设置更新失败".into());
    }
    tracing::info!(component = "snap_autostart", event = "registry_update_completed", operation_id = %request_id, request_id = %request_id, attempt = 1, stage = if enabled { "write" } else { "delete" }, status, enabled, verified = false, elapsed_ms = started.elapsed().as_millis() as u64, "注册表更新已返回，未验证生效");
    Ok(())
}
pub(super) fn autostart_enabled() -> bool {
    matches!(autostart_value(), Ok(AutostartValue::Current))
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
    } else if args == " --service--autostart" {
        AutostartValue::Current
    } else {
        AutostartValue::Corrupt
    }
}

pub(super) fn autostart_value() -> Result<AutostartValue, String> {
    let current = std::env::current_exe().map_err(|_| "无法定位截图服务程序".to_string())?;
    registry_value(&autostart_registry_path()?, &current)
}

fn registry_value(registry_path: &str, current: &Path) -> Result<AutostartValue, String> {
    let state = match read_autostart_value(registry_path)? {
        StoredAutostartValue::Absent => AutostartValue::Absent,
        StoredAutostartValue::Corrupt => AutostartValue::Corrupt,
        StoredAutostartValue::Command(command) => classify_autostart(Some(&command), current),
    };
    if state == AutostartValue::Current && is_system_disabled(registry_path)? {
        Ok(AutostartValue::SystemDisabled)
    } else {
        Ok(state)
    }
}
