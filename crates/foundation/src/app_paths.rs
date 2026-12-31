//! 应用用户状态、当前程序和安装身份。路径解析本身不创建或迁移数据。
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(windows)]
mod cli;
#[cfg(windows)]
pub use cli::{pending_cli_owns, repair_cli, repair_cli_while_resident};
mod migration;
pub use migration::{group_dir, read_group_dir, Group};

pub fn state_dir() -> Result<PathBuf, String> {
    let id = crate::logging::new_operation_id();
    let _scope =
        tracing::info_span!("state_directory", operation_id = %id, request_id = %id, attempt = 1)
            .entered();
    let started = std::time::Instant::now();
    tracing::debug!(
        event = "state_directory_requested",
        source = "ProjectDirs",
        "定位用户状态目录"
    );
    let result = state_dir_unlogged();
    let elapsed_ms = crate::logging::elapsed_ms(started);
    if let Ok(path) = &result {
        tracing::debug!(event = "state_directory_resolved", path = %path.display(), elapsed_ms, "状态目录已定位");
    } else {
        tracing::error!(
            event = "state_directory_failed",
            stage = "resolve",
            elapsed_ms,
            "无法定位状态目录"
        );
    }
    result
}

/// 日志写入线程及后台停止诊断使用：避免递归入队或在停止事件中附带完整本机路径。
pub fn state_dir_unlogged() -> Result<PathBuf, String> {
    if let Some(path) = test_directory_override(cfg!(test), |key| std::env::var_os(key))? {
        return Ok(path);
    }
    default_state_dir()
}

fn default_state_dir() -> Result<PathBuf, String> {
    directories_next::ProjectDirs::from("", "", "JchTools")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .ok_or_else(|| "无法定位秒启工具箱用户配置目录".into())
}

pub(crate) fn test_directory_override(
    enabled: bool,
    read: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<PathBuf>, String> {
    if enabled {
        if let Some(path) = read("JCHTOOLS_TEST_STATE_DIR") {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err("测试状态目录必须为绝对路径".into());
            }
            return Ok(Some(path));
        }
        // 现有隔离测试不应读写真实用户配置。
        for key in [
            "JCHTOOLS_MARKDOWN_TEST_ASSET_ROOT",
            "JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT",
        ] {
            if let Some(path) = read(key).map(PathBuf::from) {
                if !path.is_absolute() {
                    return Err("测试资产目录必须为绝对路径".into());
                }
                return Ok(Some(path.join("app-settings")));
            }
        }
    }
    Ok(None)
}

pub(crate) fn windows_apps_cli(executable: &Path, parent: &Path, windows_apps: Option<&Path>) -> bool {
    let is_command = executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("jchocr.exe"));
    is_command
        && windows_apps.is_some_and(|directory| {
            match (parent.canonicalize(), directory.canonicalize()) {
                (Ok(actual), Ok(expected)) => actual == expected,
                _ => false,
            }
        })
}

#[cfg(windows)]
pub fn installed_directory() -> Result<Option<PathBuf>, String> {
    read_installation(windows_sys::Win32::System::Registry::RegGetValueW)
}

#[cfg(windows)]
fn read_installation(query: crate::RegistryQuery) -> Result<Option<PathBuf>, String> {
    installation_value(query, r"Software\JchTools", "InstallDir")
}

#[cfg(windows)]
pub(crate) fn installation_value(
    query: crate::RegistryQuery, key: &str, name: &str,
) -> Result<Option<PathBuf>, String> {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };
    let _span = tracing::info_span!("install_location", request_id = %crate::logging::new_operation_id(),
        attempt = 1, root = "HKEY_CURRENT_USER", subkey = key, value_name = name, view = "64", value_type = "REG_SZ").entered();
    let key: Vec<u16> = key.encode_utf16().chain(Some(0)).collect();
    let value: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let flags = RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY;
    installed_directory_with(|buffer, bytes| {
        // SAFETY: 键名和值名均以 NUL 结尾；buffer 为空或至少有 bytes 字节容量。
        unsafe {
            query(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                flags,
                std::ptr::null_mut(),
                buffer.map_or(std::ptr::null_mut(), |data| data.as_mut_ptr().cast()),
                bytes,
            )
        }
    })
}

#[cfg(windows)]
fn installed_directory_with(
    mut query: impl FnMut(Option<&mut [u16]>, &mut u32) -> u32,
) -> Result<Option<PathBuf>, String> {
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
    };
    tracing::debug!(event = "settings_registry_read_started", "读取安装目录注册表");
    let mut bytes = 0;
    let status = query(None, &mut bytes);
    tracing::debug!(
        component = "xberg_settings",
        event = "settings_registry_query_result",
        stage = "size",
        status,
        bytes,
        "注册表大小查询完成"
    );
    if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(format!(
            "读取秒启工具箱安装目录注册表失败：系统错误 {status}"
        ));
    }
    if bytes == 0 || bytes % 2 != 0 {
        return Err("秒启工具箱安装目录注册表字符串无效".into());
    }
    let mut buffer = vec![0_u16; bytes as usize / 2];
    let status = query(Some(&mut buffer), &mut bytes);
    tracing::debug!(
        component = "xberg_settings",
        event = "settings_registry_query_result",
        stage = "value",
        status,
        bytes,
        "注册表读取完成"
    );
    if status != ERROR_SUCCESS {
        return Err(format!(
            "读取秒启工具箱安装目录注册表失败：系统错误 {status}"
        ));
    }
    if bytes % 2 != 0 || bytes as usize / 2 > buffer.len() {
        return Err("秒启工具箱安装目录注册表字符串无效".into());
    }
    buffer.truncate(bytes as usize / 2);
    let path = install_dir_path(&buffer)?;
    tracing::debug!(component = "xberg_settings", event = "settings_registry_directory_selected", path = %path.display(), "已读取安装目录");
    Ok(Some(path))
}

/// 注册表 InstallDir 字符串校验：去尾随 NUL 后必须是非空绝对路径且无嵌入 NUL。
#[cfg(windows)]
fn install_dir_path(buffer: &[u16]) -> Result<PathBuf, String> {
    use std::os::windows::ffi::OsStringExt;
    let Some(last) = buffer.iter().rposition(|&unit| unit != 0) else {
        return Err("秒启工具箱安装目录注册表字符串无效".into());
    };
    let units = &buffer[..=last];
    if units.contains(&0) {
        return Err("秒启工具箱安装目录注册表字符串无效".into());
    }
    let path = PathBuf::from(OsString::from_wide(units));
    if !path.is_absolute() {
        return Err("秒启工具箱安装目录注册表不是绝对路径".into());
    }
    Ok(path)
}

/// 解析本安装的控制范围。安装器把 jchocr 单独放在 WindowsApps，其他入口只用自身目录。
pub fn application_directory() -> Result<PathBuf, String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("定位当前程序失败：{error}"))?;
    resolve_application_directory(&executable, windows_apps_directory().as_deref(), installed_directory)
}

pub(crate) fn windows_apps_directory() -> Option<PathBuf> {
    directories_next::BaseDirs::new()
        .map(|dirs| dirs.data_local_dir().join("Microsoft/WindowsApps"))
}

fn resolve_application_directory(
    executable: &Path,
    windows_apps: Option<&Path>,
    registered: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<PathBuf, String> {
    let parent = executable.parent()
        .filter(|_| executable.is_absolute())
        .ok_or("无法定位当前程序所在目录")?;
    let installed = if windows_apps_cli(executable, parent, windows_apps) {
        Some(registered()?.ok_or("尚未登记秒启工具箱安装目录")?)
    } else {
        None
    };
    installed
        .as_deref()
        .unwrap_or(parent)
        .canonicalize()
        .map_err(|error| format!("无法核实秒启工具箱安装目录：{error}"))
}

/// 只有安装器完成切换并留下回执的编号目录使用原安装身份。
pub fn install_root(parent: &Path) -> &Path {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn install_dir_path_validates_registry_units() {
        let units = |text: &str| text.encode_utf16().chain([0, 0]).collect::<Vec<_>>();
        assert_eq!(
            install_dir_path(&units(r"C:\Tools\JchTools")),
            Ok(PathBuf::from(r"C:\Tools\JchTools"))
        );
        assert!(install_dir_path(&[]).is_err());
        assert!(install_dir_path(&[0, 0]).is_err());
        assert!(install_dir_path(&units("relative\\Tools")).is_err());
        let embedded: Vec<u16> = "C:\\A"
            .encode_utf16()
            .chain([0])
            .chain("B".encode_utf16())
            .collect();
        assert!(install_dir_path(&embedded).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windowsapps_uses_only_the_current_users_registered_64_bit_installation() {
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_CURRENT_USER, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
        };

        unsafe extern "system" fn query(
            root: HKEY,
            key: *const u16,
            name: *const u16,
            flags: u32,
            _: *mut u32,
            data: *mut std::ffi::c_void,
            bytes: *mut u32,
        ) -> u32 {
            use crate::test_support::registry;
            // SAFETY: 调用方按 RegGetValueW 约定传入 NUL 结尾的键名和值名。
            let matches = |ptr, expected: &str| unsafe { registry::matches(ptr, expected) };
            if root != HKEY_CURRENT_USER
                || flags != (RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY)
                || !matches(key, r"Software\JchTools")
                || !matches(name, "InstallDir")
                || bytes.is_null()
            {
                return 2;
            }
            // SAFETY: 透传调用方提供的输出缓冲区及非空容量指针。
            unsafe { registry::return_text(r"C:\已安装\工具箱", data, &mut *bytes) }
        }
        assert_eq!(
            read_installation(query),
            Ok(Some(PathBuf::from(r"C:\已安装\工具箱")))
        );
    }

    #[cfg(windows)]
    #[test]
    fn install_registry_missing_invalid_and_changed_values_are_distinct() {
        for status in [2, 3] {
            assert_eq!(
                installed_directory_with(|buffer, _| {
                    assert!(buffer.is_none());
                    status
                }),
                Ok(None)
            );
        }
        assert!(installed_directory_with(|_, _| 5).is_err_and(|error| error.contains("5")));
        for size in [0, 3] {
            assert!(installed_directory_with(|buffer, bytes| {
                assert!(buffer.is_none());
                *bytes = size;
                0
            })
            .is_err_and(|error| error.contains("字符串无效")));
        }
        assert!(installed_directory_with(|buffer, bytes| {
            if buffer.is_none() {
                *bytes = 8;
                0
            } else {
                234
            }
        })
        .is_err_and(|error| error.contains("234")));

        let path = r"C:\安装\JchTools";
        let units: Vec<_> = path.encode_utf16().chain([0]).collect();
        let capacity = (units.len() * 2) as u32;
        for invalid in [capacity - 1, capacity + 2] {
            let result = installed_directory_with(|buffer, bytes| {
                if let Some(buffer) = buffer {
                    buffer.copy_from_slice(&units);
                    *bytes = invalid;
                } else {
                    *bytes = capacity;
                }
                0
            });
            assert!(result.is_err_and(|error| error.contains("字符串无效")));
        }
        let result = installed_directory_with(|buffer, bytes| {
            let actual = (units.len() * 2) as u32;
            if let Some(buffer) = buffer {
                buffer[..units.len()].copy_from_slice(&units);
                *bytes = actual;
            } else {
                *bytes = actual + 4;
            }
            0
        });
        assert_eq!(result, Ok(Some(PathBuf::from(path))));
    }

    #[test]
    fn program_discovery_never_uses_an_arbitrary_working_directory() {
        for path in ["/", "JchTools.exe", "nested/jchocr.exe"] {
            assert!(resolve_application_directory(Path::new(path), None, || unreachable!()).is_err());
        }
    }

    // P-18：PATH 上的 jchocr 和真正随包后台使用同一安装控制范围；不扩大其他入口。
    #[test]
    fn windows_apps_cli_uses_the_registered_background_installation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let windows_apps = root.path().join("WindowsApps");
        let installed = root.path().join("active-version");
        let other = root.path().join("other/WindowsApps");
        for directory in [&windows_apps, &installed, &other] {
            std::fs::create_dir_all(directory)?;
        }

        let path = resolve_application_directory(
            &windows_apps.join("jchocr.exe"),
            Some(&windows_apps),
            || Ok(Some(installed.clone())),
        )?;
        assert_eq!(path, installed.canonicalize()?);
        let path =
            resolve_application_directory(&other.join("jchocr.exe"), Some(&windows_apps), || {
                panic!("不能读取任意同名目录的安装登记")
            })?;
        assert_eq!(path, other.canonicalize()?);
        let path = resolve_application_directory(
            &windows_apps.join("JchTools.exe"),
            Some(&windows_apps),
            || panic!("只有独立 CLI 可使用此安装登记"),
        )?;
        assert_eq!(path, windows_apps.canonicalize()?);
        assert!(resolve_application_directory(
            &windows_apps.join("jchocr.exe"),
            Some(&windows_apps),
            || Ok(None)
        )
        .is_err());
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn installed_directory() -> Result<Option<PathBuf>, String> {
    Ok(None)
}
