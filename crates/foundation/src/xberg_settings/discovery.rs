// 随包 Xberg 目录发现。
use crate::app_paths::{installed_directory, test_directory_override, windows_apps_cli, windows_apps_directory};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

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
    // 仅真实 WindowsApps 中的独立命令使用登记位置；其旁边的文件不属于安装载荷。
    let bundle = if windows_apps_cli(executable, parent, windows_apps) {
        let Some(installed) = installed_directory()? else {
            return Ok(None);
        };
        installed.join("xberg")
    } else {
        parent.join("xberg")
    };
    Ok(valid_runtime_directory(&bundle)?.then_some(bundle))
}



#[cfg(test)]
mod tests {
    use super::*;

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

}

/// 普通入口按程序目录发现，真实 WindowsApps 命令按登记的载荷位置发现。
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
    discover_bundle(&executable, windows_apps_directory().as_deref(), installed_directory)
}
