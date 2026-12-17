use super::{address, replace, wire, ClipBridge, Settings, LIMIT};
use crate::gui::gui_tests::with_gui;
use slint::{ComponentHandle, Model};
use std::time::Instant;

// CC-01：配置不能带入密码或启动外部 Git helper。
#[test]
fn repository_and_credentials_are_separate() {
    for raw in [
        "https://example.org/a/b.git",
        "git@host:repo.git",
        "ssh://git@host:2222/repo",
        "",
    ] {
        assert_eq!(address(raw).as_deref(), Ok(raw));
    }
    for raw in [
        "-u",
        "ext::command",
        "https://token@example.org/a",
        "ssh://git:pass@host/a",
        "https://host/a\noption",
    ] {
        assert!(address(raw).is_err());
    }
}

// CC-02：反向选择、多字节字符边界以及粘贴后的光标。
#[test]
fn paste_replaces_only_selected_text() {
    assert_eq!(
        replace("一段原文", "行", 9, 3, false),
        ("一行文".to_owned(), 6)
    );
    assert_eq!(replace("中A", "B", 3, 3, false), ("中BA".to_owned(), 4));
    assert_eq!(
        replace("中A", "## B", 3, 3, false),
        ("中## BA".to_owned(), 7)
    );
}

// CC-02：混合输入时首个文件标题必须从新行开始，光标留在插入正文之后。
#[test]
fn multiple_files_start_on_a_new_line() {
    let files = "## 会议.docx\n\n纪要\n\n## 说明.md\n\n正文";
    for (prefix, separator) in [
        ("混合测试：", "\n"),
        ("", ""),
        ("已有换行\n", ""),
        ("已有换行\r\n", ""),
        ("已有空行\n\n", ""),
    ] {
        let start = super::count(prefix.len());
        let draft = format!("{prefix}旧后文");
        let (text, caret) = replace(&draft, files, start + 3, start, true);
        let expected = format!("{prefix}{separator}{files}");
        assert_eq!(text, format!("{expected}后文"));
        assert_eq!(caret, super::count(expected.len()));
    }
}

// CC-01/02/04：暂停时保留手动发送、切页保留草稿、严格按 UTF-8 大小判断。
#[test]
fn paused_editor_and_recent_history() -> Result<(), String> {
    with_gui(|app| -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = root.path().join("cross-clipboard.json");
        Settings {
            repository: "https://example.org/private.git".into(),
            paused: true,
            ..Settings::default()
        }
        .save(&path)
        .map_err(|e| e.to_string())?;
        let ui = &app.ui;
        let controller = wire(ui, Ok(root.path().to_owned()));
        ui.invoke_select_tool("cross-clipboard".into());
        assert_eq!(ui.get_screen(), 12);
        let v = ui.global::<ClipBridge<'_>>();
        assert!(!controller.poll.running());
        v.invoke_replace_selection("草稿".into(), 0, 0, false);
        ui.invoke_select_tool("git-tools".into());
        ui.invoke_select_tool("cross-clipboard".into());
        assert_eq!(v.get_draft(), "草稿");
        v.invoke_replace_selection("x".repeat(LIMIT - 7).into(), 6, 6, false);
        assert!(v.get_can_send());
        v.invoke_replace_selection("x".into(), 0, 0, false);
        assert!(!v.get_can_send());
        assert_eq!(v.get_byte_count(), 1_048_576);
        for i in 0..11 {
            controller.record(ui, "接收", Instant::now(), Ok(format!("消息{i}")));
        }
        for _ in 0..2 {
            controller.record(ui, "接收", Instant::now(), Err("离线".into()));
        }
        let rows = v.get_logs();
        assert_eq!(rows.row_count(), 10);
        assert_eq!(
            rows.row_data(1).map(|r| r.summary.to_string()),
            Some("消息10".into())
        );
        assert_eq!(
            rows.row_data(9).map(|r| r.summary.to_string()),
            Some("消息2".into())
        );
        v.invoke_save_repository("".into());
        assert!(!controller.poll.running());
        assert_eq!(Settings::load(&path)?.repository, "");
        assert!(!std::fs::read_to_string(path)
            .map_err(|e| e.to_string())?
            .contains("消息"));
        Ok(())
    })?
}
