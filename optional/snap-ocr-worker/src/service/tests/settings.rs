//! 设置与启动指针文件（settings.json / launcher.json）纯文件回归：
//! 临时目录内写读，不触碰真实用户状态目录。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::service::settings::{read_launcher, test_asset_root};
use std::fs;
use std::path::PathBuf;

#[test]
fn missing_settings_file_uses_defaults_without_warning() {
    let temp = tempfile::tempdir().unwrap();
    let settings = Settings::load(temp.path());
    assert_eq!(settings.hotkey, "Ctrl+Alt+O");
    assert_eq!(settings.copy_hotkey, DEFAULT_COPY_HOTKEY);
    assert_eq!(settings.max_image_bytes, DEFAULT_MAX_IMAGE_BYTES);
    assert!(settings.warning.is_none());
    assert!(settings.main_exe.is_none());
}

#[test]
fn unreadable_settings_file_warns_and_keeps_original() {
    let temp = tempfile::tempdir().unwrap();
    // 以目录冒充 settings.json：读取失败（非 NotFound）进入默认分支。
    fs::create_dir(temp.path().join("settings.json")).unwrap();
    let settings = Settings::load(temp.path());
    assert!(settings
        .warning
        .as_deref()
        .is_some_and(|warning| warning.contains("无法读取")));
    assert!(temp.path().join("settings.json").is_dir());
}

#[test]
fn corrupt_settings_file_warns_and_is_not_overwritten() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("settings.json");
    fs::write(&file, b"{broken config").unwrap();
    let settings = Settings::load(temp.path());
    assert!(settings
        .warning
        .as_deref()
        .is_some_and(|warning| warning.contains("损坏")));
    assert_eq!(fs::read(&file).unwrap(), b"{broken config");
}

#[test]
fn missing_or_invalid_hotkey_fields_warn_with_defaults() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("settings.json"),
        br#"{"copy_hotkey":"Ctrl+Alt+C"}"#,
    )
    .unwrap();
    let settings = Settings::load(temp.path());
    assert!(settings
        .warning
        .as_deref()
        .is_some_and(|warning| warning.contains("格式无效")));

    fs::write(
        temp.path().join("settings.json"),
        br#"{"hotkey":"invalid"}"#,
    )
    .unwrap();
    let settings = Settings::load(temp.path());
    assert!(settings
        .warning
        .as_deref()
        .is_some_and(|warning| warning.contains("截图热键")));
}

#[test]
fn invalid_copy_hotkey_or_size_rejects_whole_file_to_defaults() {
    let temp = tempfile::tempdir().unwrap();
    for raw in [
        br#"{"hotkey":"Ctrl+Alt+O","copy_hotkey":"bad"}"#.as_slice(),
        br#"{"hotkey":"Ctrl+Alt+O","max_image_bytes":0}"#.as_slice(),
        br#"{"hotkey":"Ctrl+Alt+O","max_image_bytes":-1}"#.as_slice(),
        br#"{"hotkey":"Ctrl+Alt+O","max_image_bytes":"2000"}"#.as_slice(),
    ] {
        fs::write(temp.path().join("settings.json"), raw).unwrap();
        let settings = Settings::load(temp.path());
        assert!(
            settings.warning.is_some(),
            "raw={:?}",
            String::from_utf8_lossy(raw)
        );
        assert_eq!(settings.hotkey, "Ctrl+Alt+O");
        assert_eq!(settings.copy_hotkey, DEFAULT_COPY_HOTKEY);
        assert_eq!(settings.max_image_bytes, DEFAULT_MAX_IMAGE_BYTES);
    }
}

#[test]
fn legacy_file_without_new_fields_keeps_ocr_settings() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("settings.json"),
        br#"{"hotkey":"Ctrl+Shift+F8"}"#,
    )
    .unwrap();
    let settings = Settings::load(temp.path());
    assert_eq!(settings.hotkey, "Ctrl+Shift+F8");
    assert_eq!(settings.copy_hotkey, DEFAULT_COPY_HOTKEY);
    assert_eq!(settings.max_image_bytes, DEFAULT_MAX_IMAGE_BYTES);
    assert!(settings.warning.is_none());
}

#[test]
fn identical_ocr_and_copy_hotkeys_warn_but_keep_both() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("settings.json"),
        br#"{"hotkey":"Ctrl+Alt+C"}"#,
    )
    .unwrap();
    let settings = Settings::load(temp.path());
    assert_eq!(settings.hotkey, "Ctrl+Alt+C");
    assert_eq!(settings.copy_hotkey, DEFAULT_COPY_HOTKEY);
    assert!(settings
        .warning
        .as_deref()
        .is_some_and(|warning| warning.contains("冲突")));
}

#[test]
fn save_round_trips_and_second_save_replaces_existing_file() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::load(temp.path());
    settings.hotkey = "Ctrl+Shift+PageDown".into();
    settings.warning = Some("stale".into());
    settings.save(temp.path()).unwrap();
    assert!(settings.warning.is_none(), "保存成功清除警告");
    settings.max_image_bytes = 123_456;
    settings.save(temp.path()).unwrap();
    let restored = Settings::load(temp.path());
    assert_eq!(restored.hotkey, "Ctrl+Shift+PageDown");
    assert_eq!(restored.max_image_bytes, 123_456);
    assert!(!temp.path().join("settings.json.new").exists());
}

#[test]
fn failed_settings_replacement_keeps_warning_and_allows_retry() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let target = temp.path().join("settings.json");
    fs::create_dir(&target)?;
    let mut settings = Settings::load(temp.path());
    let warning = settings.warning.clone().expect("目录不能当作设置文件");
    settings.hotkey = "Ctrl+Shift+F9".into();
    assert!(settings.save(temp.path()).unwrap_err().contains("无法更新"));
    assert_eq!(settings.warning.as_deref(), Some(warning.as_str()));
    fs::remove_dir(target)?;
    settings.save(temp.path()).unwrap();
    assert!(settings.warning.is_none());
    assert_eq!(Settings::load(temp.path()).hotkey, "Ctrl+Shift+F9");
    Ok(())
}

#[test]
fn save_into_file_root_fails_with_directory_message() {
    let temp = tempfile::tempdir().unwrap();
    let file_root = temp.path().join("not-a-dir");
    fs::write(&file_root, b"x").unwrap();
    let mut settings = Settings::load(temp.path());
    let error = settings.save(&file_root).unwrap_err();
    assert!(error.contains("无法创建截图设置目录"), "{error}");
}

#[test]
fn launcher_pointer_requires_existing_absolute_file() {
    let temp = tempfile::tempdir().unwrap();
    assert!(read_launcher(temp.path()).is_none());
    let exe = temp.path().join("JchTools.exe");
    fs::write(&exe, b"fake").unwrap();
    fs::write(
        temp.path().join("launcher.json"),
        format!(
            r#"{{"main_exe":{}}}"#,
            serde_json::json!(exe.display().to_string())
        ),
    )
    .unwrap();
    assert_eq!(read_launcher(temp.path()), Some(exe.clone()));
    // 相对路径不接受。
    fs::write(
        temp.path().join("launcher.json"),
        br#"{"main_exe":"relative/JchTools.exe"}"#,
    )
    .unwrap();
    assert!(read_launcher(temp.path()).is_none());
    // 绝对但不存在不接受。
    let missing = temp.path().join("gone.exe");
    fs::write(
        temp.path().join("launcher.json"),
        format!(
            r#"{{"main_exe":{}}}"#,
            serde_json::json!(missing.display().to_string())
        ),
    )
    .unwrap();
    assert!(read_launcher(temp.path()).is_none());
    // 损坏 JSON 不接受。
    fs::write(temp.path().join("launcher.json"), b"{broken").unwrap();
    assert!(read_launcher(temp.path()).is_none());
    // 设置加载顺带读入有效启动指针。
    fs::write(
        temp.path().join("launcher.json"),
        format!(
            r#"{{"main_exe":{}}}"#,
            serde_json::json!(exe.display().to_string())
        ),
    )
    .unwrap();
    let settings = Settings::load(temp.path());
    assert_eq!(settings.main_exe, Some(exe));
}

#[test]
fn test_asset_root_only_accepts_absolute_paths() {
    assert_eq!(test_asset_root(None), None);
    assert_eq!(
        test_asset_root(Some(PathBuf::from("relative").into_os_string())),
        None
    );
    let absolute = std::env::temp_dir();
    assert_eq!(
        test_asset_root(Some(absolute.clone().into_os_string())),
        Some(absolute)
    );
}
