//! 登录启动归类回归（纯逻辑）：命令解析、归类、警告文案与测试子键派生。
//! 注册表读写已删除；生产读写路径由编译与人工审查保障。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::service::autostart::{
    approval_registry_path, classify_autostart, test_registry_path, AutostartValue,
};
use std::path::Path;

// 覆盖 O-15：显式保存关闭必须删除本功能的损坏启动项，而非仅显示关闭。
#[test]
fn explicit_disabled_save_repairs_corrupt_autostart() {
    assert!(autostart_update_required(AutostartValue::Corrupt, false));
    assert!(autostart_update_required(AutostartValue::Corrupt, true));
    assert!(!autostart_update_required(AutostartValue::Absent, false));
    assert!(!autostart_update_required(AutostartValue::Current, true));
    assert!(autostart_update_required(AutostartValue::Current, false));
    assert!(autostart_update_required(AutostartValue::Absent, true));
    assert!(autostart_update_required(AutostartValue::Other, true));
    assert!(!autostart_update_required(AutostartValue::Other, false));
    assert!(autostart_update_required(
        AutostartValue::SystemDisabled,
        true
    ));
    assert!(!autostart_update_required(
        AutostartValue::SystemDisabled,
        false
    ));
}

// 覆盖 S8-05：不可解析视为损坏；合法命令指向其他路径时不得推定归属。
#[test]
fn autostart_value_classification_rejects_corrupt_entries() {
    let current = Path::new(r"C:\app\worker\v1\snap-ocr-worker.exe");
    assert_eq!(classify_autostart(None, current), AutostartValue::Absent);
    assert_eq!(
        classify_autostart(Some(""), current),
        AutostartValue::Corrupt,
        "空串是损坏值，不是已启用（S8-05）"
    );
    assert_eq!(
        classify_autostart(Some("垃圾值"), current),
        AutostartValue::Corrupt
    );
    assert_eq!(
        classify_autostart(
            Some(r#""C:\Windows\System32\notepad.exe" --service--autostart"#),
            current
        ),
        AutostartValue::Other,
        "不能改写其他程序的合法命令"
    );
    assert_eq!(
        classify_autostart(Some(r#""C:\app\worker\v1\snap-ocr-worker.exe""#), current),
        AutostartValue::Corrupt,
        "缺 --service--autostart 参数不可判为本服务的值"
    );
    assert_eq!(
        classify_autostart(
            Some(r#""C:\app\worker\v1\snap-ocr-worker.exe" --service--autostart"#),
            current
        ),
        AutostartValue::Current
    );
    assert_eq!(
        classify_autostart(
            Some(r#""C:\app\worker\v9\snap-ocr-worker.exe" --service--autostart"#),
            current
        ),
        AutostartValue::Other,
        "不能仅靠同名程序推定本安装曾移动"
    );
}

#[test]
fn classification_handles_case_leading_space_and_relative_targets() {
    let current = Path::new(r"C:\app\worker\v1\snap-ocr-worker.exe");
    // 路径大小写不敏感。
    assert_eq!(
        classify_autostart(
            Some(r#""c:\APP\worker\v1\SNAP-OCR-WORKER.EXE" --service--autostart"#),
            current
        ),
        AutostartValue::Current
    );
    // 前导空白被 trim。
    assert_eq!(
        classify_autostart(
            Some(r#"   "C:\app\worker\v1\snap-ocr-worker.exe" --service--autostart"#),
            current
        ),
        AutostartValue::Current
    );
    // 相对路径不可解析为有效启动命令。
    assert_eq!(
        classify_autostart(
            Some(r#""worker\v1\snap-ocr-worker.exe" --service--autostart"#),
            current
        ),
        AutostartValue::Corrupt
    );
    // 未带引号的绝对路径同样不可解析。
    assert_eq!(
        classify_autostart(
            Some(r"C:\app\worker\v1\snap-ocr-worker.exe --service--autostart"),
            current
        ),
        AutostartValue::Corrupt
    );
    // 参数带尾随空格不等于约定参数串。
    assert_eq!(
        classify_autostart(
            Some(r#""C:\app\worker\v1\snap-ocr-worker.exe" --service--autostart "#),
            current
        ),
        AutostartValue::Corrupt
    );
}

#[test]
fn autostart_value_warnings_cover_every_classification() {
    assert!(AutostartValue::Other
        .warning()
        .is_some_and(|warning| warning.contains("其他副本")));
    assert!(AutostartValue::Corrupt
        .warning()
        .is_some_and(|warning| warning.contains("损坏")));
    assert!(AutostartValue::SystemDisabled
        .warning()
        .is_some_and(|warning| warning.contains("关闭登录启动")));
    assert_eq!(AutostartValue::Current.warning(), None);
    assert_eq!(AutostartValue::Absent.warning(), None);
}

#[test]
fn approval_path_derives_from_run_path() {
    assert_eq!(
        approval_registry_path(r"Software\Microsoft\Windows\CurrentVersion\Run"),
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
    );
    assert_eq!(
        approval_registry_path(r"Software\JchTools\Tests\SnapOcr\unit-1"),
        r"Software\JchTools\Tests\SnapOcr\unit-1\StartupApproved"
    );
}

#[test]
fn test_registry_path_hashes_absolute_root_and_rejects_relative() {
    let root = std::env::temp_dir();
    let hashed = test_registry_path(Some(root.clone().into_os_string())).unwrap();
    assert!(
        hashed.starts_with(r"Software\JchTools\Tests\SnapOcr\"),
        "{hashed}"
    );
    let digest = hashed.rsplit('\\').next().unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    //  同根同摘要（确定性）。
    assert_eq!(
        test_registry_path(Some(root.into_os_string())).unwrap(),
        hashed
    );
    let rejected = test_registry_path(Some("relative/root".into()));
    assert!(rejected.is_err_and(|error| error.contains("绝对路径")));
    assert_eq!(
        test_registry_path(None).unwrap(),
        format!(
            r"Software\JchTools\Tests\SnapOcr\unit-{}",
            std::process::id()
        )
    );
}
