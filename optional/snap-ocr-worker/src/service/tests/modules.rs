//! 后台模块分派纯逻辑：未启动的跨剪贴板接收器状态与拒绝路径。
//! 真实接收器/统一后台监听涉及外部进程与管道，不在本文件覆盖。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::service::modules::clipboard_command;

#[test]
fn clipboard_status_without_receiver_is_default_empty_status() {
    let mut clipboard = None;
    let response = clipboard_command(&mut clipboard, "status").unwrap();
    let value: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert!(value.is_object());
    assert_eq!(value["error"].as_str(), Some(""));
    assert!(clipboard.is_none(), "status 查询不得启动接收器");
}

#[test]
fn clipboard_actions_without_receiver_are_rejected() {
    let mut clipboard = None;
    assert_eq!(
        clipboard_command(&mut clipboard, "log:1").unwrap_err(),
        "剪贴板接收未开启"
    );
    assert_eq!(
        clipboard_command(&mut clipboard, "copy:1").unwrap_err(),
        "剪贴板接收未开启"
    );
    assert_eq!(
        clipboard_command(&mut clipboard, "bogus").unwrap_err(),
        "剪贴板接收未开启"
    );
}
