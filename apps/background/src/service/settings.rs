//! 截图服务的状态根定位与 settings.json / launcher.json 持久化。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};
use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};

use super::tray;

pub(super) struct Settings {
    pub(super) hotkey: String,
    pub(super) copy_hotkey: String,
    pub(super) max_image_bytes: usize,
    pub(super) main_exe: Option<PathBuf>,
    pub(super) warning: Option<String>,
}
impl Settings {
    /// 内存默认值 + 可选警告（加载失败各分支共用同一构造，警告文案逐字保留）。
    fn defaults(root: &Path, warning: Option<&str>) -> Self {
        Self {
            hotkey: "Ctrl+Alt+O".into(),
            copy_hotkey: super::DEFAULT_COPY_HOTKEY.into(),
            max_image_bytes: super::DEFAULT_MAX_IMAGE_BYTES,
            main_exe: read_launcher(root),
            warning: warning.map(str::to_string),
        }
    }
    pub(super) fn load(root: &Path) -> Self {
        let started = Instant::now();
        tracing::debug!(
            component = "snap_ocr_service",
            event = "ocr_settings_load_started",
            "开始加载截图设置"
        );
        let Ok(path) = preference_path(root, jchtools_foundation::app_paths::read_group_dir) else {
            return Self::defaults(root, Some("无法核实截图设置的迁移状态，正在使用内存默认值；原文件未覆盖"));
        };
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(
                    component = "snap_ocr_service",
                    event = "ocr_settings_defaulted",
                    stage = "read",
                    result = "not_found",
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "截图设置未保存，使用默认设置"
                );
                return Self::defaults(root, None);
            }
            Err(_) => {
                tracing::warn!(
                    component = "snap_ocr_service",
                    event = "ocr_settings_defaulted",
                    stage = "read",
                    error_type = "io",
                    elapsed_ms = crate::logging::elapsed_ms(started),
                    "截图设置无法读取，使用内存默认设置"
                );
                return Self::defaults(
                    root,
                    Some("截图设置文件无法读取，正在使用内存默认值；原文件未覆盖"),
                );
            }
        };
        let Ok(value) = serde_json::from_slice::<Value>(&raw) else {
            tracing::warn!(
                component = "snap_ocr_service",
                event = "ocr_settings_defaulted",
                stage = "decode",
                error_type = "invalid_json",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图设置损坏，使用内存默认设置"
            );
            return Self::defaults(
                root,
                Some("截图设置文件损坏，正在使用内存默认值；原文件未覆盖"),
            );
        };
        let Some(hotkey) = value.get("hotkey").and_then(Value::as_str) else {
            tracing::warn!(
                component = "snap_ocr_service",
                event = "ocr_settings_defaulted",
                stage = "schema",
                error_type = "missing_hotkey",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图设置格式无效，使用内存默认设置"
            );
            return Self::defaults(root, Some("截图设置格式无效，原文件未覆盖"));
        };
        if tray::parse_hotkey(hotkey).is_err() {
            tracing::warn!(
                component = "snap_ocr_service",
                event = "ocr_settings_defaulted",
                stage = "hotkey",
                error_type = "invalid_hotkey",
                elapsed_ms = crate::logging::elapsed_ms(started),
                "截图热键配置无效，使用内存默认设置"
            );
            return Self::defaults(root, Some("保存的截图热键无效，原文件未覆盖"));
        }
        // 旧文件缺少新增字段时保留 OCR 设置，仅为复制补默认值。
        let copy_hotkey = match value.get("copy_hotkey") {
            None => super::DEFAULT_COPY_HOTKEY,
            Some(value) => match value.as_str().filter(|key| tray::parse_hotkey(key).is_ok()) {
                Some(key) => key,
                None => {
                    return Self::defaults(root, Some("保存的图片复制快捷键无效，原文件未覆盖"))
                }
            },
        };
        let max_image_bytes = match value.get("max_image_bytes") {
            None => super::DEFAULT_MAX_IMAGE_BYTES,
            Some(value) => match value
                .as_u64()
                .and_then(|size| usize::try_from(size).ok())
                .filter(|size| *size > 0)
            {
                Some(size) => size,
                None => {
                    return Self::defaults(
                        root,
                        Some("保存的最大图片大小必须是可表示的正整数字节数，原文件未覆盖"),
                    )
                }
            },
        };
        tracing::debug!(
            component = "snap_ocr_service",
            event = "ocr_settings_load_completed",
            elapsed_ms = crate::logging::elapsed_ms(started),
            result = "loaded",
            "截图设置已加载"
        );
        Self {
            hotkey: hotkey.to_string(),
            copy_hotkey: copy_hotkey.to_string(),
            max_image_bytes,
            main_exe: read_launcher(root),
            warning: (tray::parse_hotkey(hotkey).ok() == tray::parse_hotkey(copy_hotkey).ok())
                .then(|| "OCR 与图片复制快捷键冲突，请修改图片复制快捷键；OCR 设置已保留".into()),
        }
    }
    pub(super) fn save(&mut self, root: &Path) -> Result<(), String> {
        let target = preference_path(root, jchtools_foundation::app_paths::group_dir)?;
        let directory = target.parent().ok_or("无法定位截图设置目录")?;
        fs::create_dir_all(directory).map_err(|_| "无法创建截图设置目录".to_string())?;
        let staged = target.with_extension("json.new");
        let bytes = serde_json::to_vec(&json!({"hotkey":self.hotkey,"copy_hotkey":self.copy_hotkey,"max_image_bytes":self.max_image_bytes}))
            .map_err(|_| "无法编码截图设置".to_string())?;
        fs::write(&staged, bytes).map_err(|_| "无法保存截图设置".to_string())?;
        if fs::rename(&staged, &target).is_err() {
            // Windows rename 不覆盖已有文件；先原子替换目标文件。
            if replace_file(&staged, &target).is_err() {
                return Err("无法更新截图设置文件".into());
            }
        }
        self.warning = None;
        Ok(())
    }
}

fn preference_path(
    runtime_root: &Path,
    select: impl FnOnce(&Path, jchtools_foundation::app_paths::Group) -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    use jchtools_foundation::app_paths::state_dir_unlogged;
    let state = runtime_root.ends_with("snap-ocr").then(state_dir_unlogged).transpose()?;
    preference_path_at(runtime_root, state.as_deref(), select)
}

fn preference_path_at(
    runtime_root: &Path,
    state: Option<&Path>,
    select: impl FnOnce(&Path, jchtools_foundation::app_paths::Group) -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    use jchtools_foundation::app_paths::Group;
    if let Some(root) = state.filter(|root| runtime_root.parent() == Some(*root) && runtime_root.ends_with("snap-ocr")) {
        return Ok(select(root, Group::Config)?.join("snap-ocr/settings.json"));
    }
    // 运行根的显式测试覆盖仍与该测试共享，且不会从父目录猜旧用户数据。
    Ok(runtime_root.join("settings.json"))
}

/// 最近一次主程序路径供托盘打开主界面、设置及初始化入口唤起 GUI；独立于用户设置。
/// 设置损坏时不覆盖原文件，单独保存此启动指针。
pub(super) fn read_launcher(root: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(root.join("launcher.json")).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    value
        .get("main_exe")?
        .as_str()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
}
pub(super) fn save_launcher(root: &Path, path: &Path) -> Result<(), String> {
    fs::create_dir_all(root).map_err(|_| "无法更新主程序路径".to_string())?;
    let target = root.join("launcher.json");
    let staged = root.join("launcher.json.new");
    let bytes = serde_json::to_vec(&json!({"main_exe":path.display().to_string()}))
        .map_err(|_| "无法编码主程序路径".to_string())?;
    fs::write(&staged, bytes).map_err(|_| "无法更新主程序路径".to_string())?;
    if fs::rename(&staged, &target).is_err() {
        replace_file(&staged, &target)?;
    }
    Ok(())
}
fn replace_file(from: &Path, to: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let source: Vec<u16> = from
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let target: Vec<u16> = to
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: 两个宽字符串带 NUL；REPLACE_EXISTING 同卷原子替换，不暴露半份设置。
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), MOVEFILE_REPLACE_EXISTING) } == 0 {
        return Err("设置文件替换失败".into());
    }
    Ok(())
}

/// 测试资产根覆盖：仅接受绝对路径，相对路径视为未覆盖（回退正常定位）。
pub(super) fn test_asset_root(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|p| p.is_absolute())
}

pub(super) fn root() -> Result<PathBuf, String> {
    let override_value = if cfg!(test) {
        std::env::var_os("JCHTOOLS_SNAP_OCR_TEST_ASSET_ROOT")
    } else {
        None
    };
    root_with(
        override_value,
        std::env::current_exe,
        jchtools_foundation::app_paths::state_dir,
    )
}

fn root_with(
    override_value: Option<std::ffi::OsString>,
    executable: impl FnOnce() -> std::io::Result<PathBuf>,
    state_dir: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    if let Some(path) = test_asset_root(override_value) {
        return Ok(path);
    }
    locate_root(executable(), state_dir)
}

fn locate_root(
    executable: std::io::Result<PathBuf>,
    state_dir: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    use jchtools_foundation::app_identity::{BACKGROUND_EXE, DESKTOP_EXE};

    let executable = executable.map_err(|_| "无法定位工具箱后台程序".to_string())?;
    if !executable
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(BACKGROUND_EXE))
        || !executable
            .parent()
            .is_some_and(|parent| parent.join(DESKTOP_EXE).is_file())
    {
        return Err("未安装工具箱随包后台；请修复安装或准备完整开发运行目录".into());
    }
    state_dir().map(|root| root.join("snap-ocr"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    #[test]
    fn screenshot_startup_reads_legacy_then_the_committed_preferences_without_relocating_launcher() -> Result<(), Box<dyn std::error::Error>> {
        use jchtools_foundation::app_paths::{group_dir, read_group_dir};
        let temp = tempfile::tempdir()?;
        let state = temp.path();
        let root = state.join("snap-ocr");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("settings.json"), br#"{"hotkey":"Ctrl+Shift+O"}"#)?;
        std::fs::write(root.join("launcher.json"), b"unchanged")?;
        let old = super::preference_path_at(&root, Some(state), read_group_dir)?;
        assert_eq!(old, root.join("settings.json"));
        assert!(!state.join("config").exists());
        let written = super::preference_path_at(&root, Some(state), group_dir)?;
        assert_eq!(std::fs::read(&written)?, br#"{"hotkey":"Ctrl+Shift+O"}"#);
        std::fs::write(&written, br#"{"hotkey":"Ctrl+Alt+O"}"#)?;
        assert_eq!(super::preference_path_at(&root, Some(state), read_group_dir)?, written);
        assert_eq!(std::fs::read(old)?, br#"{"hotkey":"Ctrl+Shift+O"}"#);
        assert_eq!(std::fs::read(root.join("launcher.json"))?, b"unchanged");
        Ok(())
    }

    use super::*;

    #[test]
    fn colocated_background_uses_shared_state_but_legacy_asset_worker_is_not_started(
    ) -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let install = tmp.path().join("install");
        fs::create_dir(&install)?;
        fs::write(install.join("JchTools.exe"), b"")?;
        let state = tmp.path().join("state");
        assert_eq!(
            locate_root(
                Ok(install.join("JchTools.Background.exe")),
                || Ok(state.clone())
            )
            .unwrap(),
            state.join("snap-ocr")
        );
        for image in [
            tmp.path().join("worker/v1/snap-ocr-worker.exe"),
            install.join("snap-ocr-worker.exe"),
            tmp.path().join("JchTools.Background.exe"),
        ] {
            assert!(
                locate_root(Ok(image), || panic!("非随包后台不得读取用户状态"))
                    .unwrap_err()
                    .contains("未安装工具箱随包后台")
            );
        }
        assert_eq!(
            locate_root(Ok(install.join("JchTools.Background.exe")), || Err(
                "状态目录不可写".into()
            )),
            Err("状态目录不可写".into())
        );
        assert!(locate_root(Err(std::io::Error::other("test")), || panic!(
            "程序位置未知"
        ))
        .unwrap_err()
        .contains("无法定位"));
        Ok(())
    }

    #[test]
    fn unreadable_and_invalid_settings_preserve_original_entries_and_launcher(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let main = tmp.path().join("JchTools.exe");
        fs::write(&main, b"")?;
        save_launcher(tmp.path(), &main)?;
        let path = tmp.path().join("settings.json");
        fs::create_dir(&path)?;
        let (settings, logs) = crate::service::record_test_logs(|| Settings::load(tmp.path()));
        assert!(settings.warning.unwrap().contains("无法读取"));
        assert!(logs.iter().any(|fields| fields
            .get("error_type")
            .is_some_and(|reason| reason == "io")));
        assert_eq!(settings.main_exe.as_deref(), Some(main.as_path()));
        assert!(path.is_dir());
        fs::remove_dir(&path)?;
        for (raw, warning, stage) in [
            ("{", "损坏", Some("decode")),
            (
                r#"{"copy_hotkey":"Ctrl+Shift+F9"}"#,
                "格式无效",
                Some("schema"),
            ),
            (r#"{"hotkey":"F11"}"#, "截图热键无效", Some("hotkey")),
            (
                r#"{"hotkey":"Ctrl+Alt+O","copy_hotkey":"Ctrl+Shift+"}"#,
                "复制快捷键无效",
                None,
            ),
            (
                r#"{"hotkey":"Ctrl+Alt+O","max_image_bytes":0}"#,
                "正整数字节数",
                None,
            ),
            (r#"{"hotkey":"Alt+Ctrl+C"}"#, "快捷键冲突", None),
        ] {
            fs::write(&path, raw)?;
            let (settings, logs) = crate::service::record_test_logs(|| Settings::load(tmp.path()));
            if let Some(stage) = stage {
                assert!(logs
                    .iter()
                    .any(|fields| fields.get("stage").is_some_and(|value| value == stage)));
            }
            assert!(settings.warning.unwrap().contains(warning));
            assert_eq!(settings.main_exe.as_deref(), Some(main.as_path()));
            assert_eq!(fs::read_to_string(&path)?, raw);
        }
        Ok(())
    }

    #[test]
    fn absolute_test_root_takes_priority_but_relative_override_cannot_escape_installation(
    ) -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let override_path = dir.path().join("assets");
        assert_eq!(
            root_with(
                Some(override_path.as_os_str().to_owned()),
                || panic!("绝对覆盖不检查当前程序路径"),
                || panic!("绝对覆盖不能读用户状态目录"),
            )
            .unwrap(),
            override_path,
        );
        fs::write(dir.path().join("JchTools.exe"), b"")?;
        let state = dir.path().join("state");
        assert_eq!(
            root_with(
                Some("assets".into()),
                || Ok(dir.path().join("JchTools.Background.exe")),
                || Ok(state.clone()),
            )
            .unwrap(),
            state.join("snap-ocr"),
        );
        Ok(())
    }

    #[test]
    fn failed_settings_replacement_keeps_warning_until_user_can_retry(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let target = tmp.path().join("settings.json");
        fs::create_dir(&target)?;
        let contents = target.join("do-not-delete");
        fs::write(&contents, "original")?;
        let mut settings = Settings::load(tmp.path());
        let warning = settings.warning.clone().unwrap();
        settings.hotkey = "Ctrl+Shift+F9".into();

        assert_eq!(
            settings.save(tmp.path()),
            Err("无法更新截图设置文件".into())
        );
        assert_eq!(settings.warning.as_deref(), Some(warning.as_str()));
        assert_eq!(fs::read_to_string(&contents)?, "original");

        fs::remove_dir_all(&target)?;
        settings.save(tmp.path())?;
        let saved = Settings::load(tmp.path());
        assert_eq!(saved.hotkey, "Ctrl+Shift+F9");
        assert!(saved.warning.is_none());
        Ok(())
    }

    #[test]
    fn launcher_update_rejects_failed_replace_without_disturbing_valid_target(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let launcher = tmp.path().join("launcher.json");
        let first = tmp.path().join("JchTools.exe");
        let second = tmp.path().join("Toolkit.exe");
        fs::write(&first, b"")?;
        fs::write(&second, b"")?;
        save_launcher(tmp.path(), &first)?;
        fs::create_dir(tmp.path().join("launcher.json.new"))?;
        assert!(save_launcher(tmp.path(), &second).is_err());
        assert_eq!(read_launcher(tmp.path()), Some(first));
        fs::remove_dir(tmp.path().join("launcher.json.new"))?;
        save_launcher(tmp.path(), &second)?;
        assert_eq!(read_launcher(tmp.path()), Some(second.clone()));
        fs::remove_file(second)?;
        assert!(read_launcher(tmp.path()).is_none());
        fs::remove_file(&launcher)?;
        fs::create_dir(&launcher)?;
        assert!(save_launcher(tmp.path(), tmp.path()).is_err());
        assert!(launcher.is_dir());
        Ok(())
    }
}
