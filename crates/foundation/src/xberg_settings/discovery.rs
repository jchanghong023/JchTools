// 目录发现：测试覆盖、随包目录定位与 Windows 注册表安装位置（installed_directory）。
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(super) fn test_directory_override(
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

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BundleOverride {
    Unchanged,
    Isolated(Option<PathBuf>),
}

/// 测试隔离同时覆盖随包目录和注册表；生产策略不读取测试环境变量。
pub(super) fn test_bundle_override(
    enabled: bool,
    read: impl Fn(&str) -> Option<OsString>,
) -> Result<BundleOverride, String> {
    if !enabled {
        return Ok(BundleOverride::Unchanged);
    }
    if let Some(path) = read("JCHTOOLS_TEST_BUNDLED_XBERG_DIR") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("测试随包 Xberg 目录必须为绝对路径".into());
        }
        return Ok(BundleOverride::Isolated(Some(path)));
    }
    if test_directory_override(true, read)?.is_some() {
        return Ok(BundleOverride::Isolated(None));
    }
    Ok(BundleOverride::Unchanged)
}

pub(super) fn valid_runtime_directory(path: &Path) -> Result<bool, String> {
    if !path.is_absolute() {
        return Ok(false);
    }
    let exists = |member: &Path, directory: bool| -> Result<bool, String> {
        match std::fs::metadata(member) {
            Ok(metadata) => Ok(if directory {
                metadata.is_dir()
            } else {
                metadata.is_file()
            }),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(format!("检查 Xberg 运行目录失败：{error}")),
        }
    };
    Ok(exists(path, true)? && exists(&path.join("xberg.exe"), false)?)
}

pub(super) fn discover_bundle(
    executable: &Path,
    windows_apps: Option<&Path>,
    installed_directory: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<Option<PathBuf>, String> {
    tracing::debug!(component = "xberg_settings", event = "settings_bundle_discovery_started", executable = %executable.display(), windows_apps = ?windows_apps, "发现随包目录");
    let result = discover_bundle_inner(executable, windows_apps, installed_directory);
    if let Ok(path) = &result {
        tracing::debug!(component = "xberg_settings", event = "settings_bundle_discovery_completed", path = ?path, "随包目录发现完成");
    } else {
        tracing::warn!(
            component = "xberg_settings",
            event = "settings_bundle_discovery_failed",
            "随包目录发现失败"
        );
    }
    result
}

fn discover_bundle_inner(
    executable: &Path,
    windows_apps: Option<&Path>,
    installed_directory: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<Option<PathBuf>, String> {
    let parent = executable.parent().ok_or("无法定位当前程序所在目录")?;
    let sibling = parent.join("xberg");
    if valid_runtime_directory(&sibling)? {
        return Ok(Some(sibling));
    }
    // 仅当前用户真实 WindowsApps 中的独立 jchocr 可读取安装器登记。
    // 解析目录身份，不能让任意同名目录或目录链接扩大入口范围。
    if !windows_apps_cli(executable, parent, windows_apps) {
        return Ok(None);
    }
    if let Some(installed) = installed_directory()? {
        let bundled = installed.join("xberg");
        if valid_runtime_directory(&bundled)? {
            return Ok(Some(bundled));
        }
    }
    Ok(None)
}

fn windows_apps_cli(executable: &Path, parent: &Path, windows_apps: Option<&Path>) -> bool {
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
pub(super) fn installed_directory() -> Result<Option<PathBuf>, String> {
    read_installation(windows_sys::Win32::System::Registry::RegGetValueW)
}

#[cfg(windows)]
fn read_installation(query: crate::RegistryQuery) -> Result<Option<PathBuf>, String> {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };
    let key: Vec<u16> = "Software\\JchTools".encode_utf16().chain(Some(0)).collect();
    let value: Vec<u16> = "InstallDir".encode_utf16().chain(Some(0)).collect();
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
    let _scope = tracing::info_span!("install_location", request_id = %crate::logging::new_operation_id(), attempt = 1).entered();
    tracing::debug!(
        component = "xberg_settings",
        event = "settings_registry_read_started",
        root = "HKEY_CURRENT_USER",
        subkey = "Software\\JchTools",
        value_name = "InstallDir",
        view = "64",
        value_type = "REG_SZ",
        "读取安装目录注册表"
    );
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
    let windows_apps = directories_next::BaseDirs::new()
        .map(|dirs| dirs.data_local_dir().join("Microsoft/WindowsApps"));
    resolve_application_directory(&executable, windows_apps.as_deref(), installed_directory)
}

fn resolve_application_directory(
    executable: &Path,
    windows_apps: Option<&Path>,
    registered: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<PathBuf, String> {
    let parent = executable.parent().ok_or("无法定位当前程序所在目录")?;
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
    fn windowsapps_bundle_propagates_registry_error_and_missing_installation() -> Result<(), String>
    {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let executable = root.path().join("jchocr.exe");
        let alias = Some(root.path());
        assert_eq!(
            discover_bundle(&executable, alias, || Err("install lookup failed".into())),
            Err("install lookup failed".into())
        );
        assert_eq!(discover_bundle(&executable, alias, || Ok(None)), Ok(None));
        assert_eq!(
            discover_bundle(&executable, alias, || Ok(Some(root.path().join("missing")))),
            Ok(None)
        );
        Ok(())
    }

    #[test]
    fn resolve_application_directory_rejects_root_executable() {
        assert!(resolve_application_directory(Path::new("/"), None, || unreachable!()).is_err());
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
fn installed_directory() -> Result<Option<PathBuf>, String> {
    Ok(None)
}

/// 优先发现安装目录内的运行时；WindowsApps CLI 再读取安装器登记的目录。
pub fn bundled_directory() -> Result<Option<PathBuf>, String> {
    if let BundleOverride::Isolated(isolated) =
        test_bundle_override(cfg!(test), |key| std::env::var_os(key))?
    {
        return match isolated {
            Some(path) if valid_runtime_directory(&path)? => Ok(Some(path)),
            _ => Ok(None),
        };
    }
    let executable =
        std::env::current_exe().map_err(|error| format!("定位当前程序失败：{error}"))?;
    let windows_apps = directories_next::BaseDirs::new()
        .map(|dirs| dirs.data_local_dir().join("Microsoft/WindowsApps"));
    discover_bundle(&executable, windows_apps.as_deref(), installed_directory)
}
