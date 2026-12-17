use super::{address, replace, wire, ClipBridge, Item, Receipt, Settings, LIMIT};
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
    assert_eq!(replace("一段原文", "行", 9, 3), ("一行文".to_owned(), 6));
    assert_eq!(replace("中A", "B", 3, 3), ("中BA".to_owned(), 4));
    assert_eq!(replace("中A", "## B", 3, 3), ("中## BA".to_owned(), 7));
}

// CC-03：多文件标题现在由接收端生成，不能接在已有文字的行尾。
#[test]
fn multiple_files_start_on_a_new_line() {
    for prefix in [
        "混合测试：",
        "",
        "已有换行\n",
        "已有换行\r\n",
        "已有空行\n\n",
    ] {
        let items = vec![
            Item::Text(prefix.into()),
            Item::File("会议.txt".into(), "纪要".as_bytes().to_vec()),
            Item::File("说明.md".into(), "正文".as_bytes().to_vec()),
            Item::Text("后文".into()),
        ];
        let (text, errors) = super::convert::render(items, &false.into()).unwrap();
        assert!(errors.is_empty());
        let separator = if prefix.is_empty() { "" } else { "\n\n" };
        assert_eq!(
            text,
            format!("{prefix}{separator}## 会议.txt\n\n纪要\n\n## 说明.md\n\n正文\n\n后文")
        );
    }
}

// CC-03：新版本或暂停取代旧任务，已取消的写入不得接触真实剪贴板。
#[test]
fn superseded_delivery_cannot_write() {
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let old = super::Delivery {
        oid: "old".into(),
        cancel: cancel.clone(),
    };
    drop(old);
    assert!(cancel.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        super::write_clipboard("旧内容", &cancel, &false.into()).unwrap_err(),
        "已取消接收"
    );
}

#[cfg(windows)]
#[test]
fn committed_exit_blocks_late_clipboard_write_even_with_uncancelled_token() {
    with_gui(|app| {
        let controller = wire(&app.ui, Err("隔离剪贴板配置".into()));
        controller.stop_for_exit();
        assert_eq!(
            super::write_clipboard("迟到的转换结果", &false.into(), &controller.closed)
                .unwrap_err(),
            "已取消接收",
        );
    })
    .unwrap();
}

// CC-02/03：保留加入时的文件字节；接收时追加标题造成的增长不受传输限额约束。
#[test]
fn file_snapshot_survives_source_changes_and_conversion_can_expand() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("首个.txt");
    let second = root.path().join("第二个.txt");
    std::fs::write(&first, vec![b'a'; LIMIT - 1]).unwrap();
    std::fs::write(&second, b"b").unwrap();
    let files = || super::Input::Files(vec![first.clone(), second.clone()]).prepare();
    let items = files().unwrap();
    std::fs::write(&second, b"xx").unwrap();
    assert!(files().unwrap_err().contains("1 MB"));
    std::fs::remove_file(&first).unwrap();
    let (text, errors) = super::convert::render(items, &false.into()).unwrap();
    assert!(errors.is_empty());
    assert!(text.len() > LIMIT);
    assert!(text.starts_with("## 首个.txt\n\na"));
    assert!(text.ends_with("\n\n## 第二个.txt\n\nb"));
}

// CC-02：大段粘贴不能让编辑器排版全文。
#[test]
fn large_paste_keeps_editor_bounded() -> Result<(), String> {
    with_gui(|app| -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let ui = &app.ui;
        let controller = wire(ui, Ok(root.path().to_owned()));
        ui.invoke_select_tool("cross-clipboard".into());
        let v = ui.global::<ClipBridge<'_>>();
        v.invoke_replace_selection("x".repeat(10_240).into(), 0, 0);
        assert_eq!(v.get_draft().len(), 10_240);
        v.invoke_replace_selection("x".into(), 10_240, 10_240);
        assert_eq!(v.get_byte_count(), 10_241);
        assert!(v.get_draft().len() <= 10_240, "超长粘贴被送进了编辑框");
        let row = v.get_parts().row_data(0).unwrap();
        assert!(!row.editable && row.preview.len() <= 60);
        assert_eq!(
            controller.draft.borrow().snapshot(&v)[0].as_ref(),
            &Item::Text("x".repeat(10_241))
        );
        v.invoke_clear();
        v.invoke_replace_selection("开头".into(), 0, 0);
        controller
            .draft
            .borrow_mut()
            .append(&v, vec![Item::File("1.txt".into(), b"body".to_vec())]);
        v.invoke_replace_selection("结尾".into(), 0, 0);
        v.invoke_edit_part(0);
        assert_eq!(v.get_draft(), "开头");
        v.invoke_replace_selection("新".into(), 0, 0);
        v.invoke_edit_part(0);
        let items = controller.draft.borrow().snapshot(&v);
        assert_eq!(*items[0], Item::Text("新开头".into()));
        assert_eq!(*items[1], Item::File("1.txt".into(), b"body".to_vec()));
        assert_eq!(*items[2], Item::Text("结尾".into()));
        v.invoke_remove_part(1);
        assert_eq!(v.get_byte_count(), 15);
        Ok(())
    })?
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
        v.invoke_replace_selection("草稿".into(), 0, 0);
        ui.invoke_select_tool("git-tools".into());
        ui.invoke_select_tool("cross-clipboard".into());
        assert_eq!(v.get_draft(), "草稿");
        v.invoke_replace_selection("x".repeat(LIMIT - 7).into(), 6, 6);
        assert!(v.get_can_send());
        v.invoke_replace_selection("x".into(), 0, 0);
        assert!(v.get_can_send());
        assert_eq!(v.get_byte_count(), 1_048_576);
        assert!(!v.get_too_large());
        v.invoke_replace_selection("x".into(), 1, 1);
        assert!(!v.get_can_send());
        assert_eq!(v.get_byte_count(), 1_048_577);
        assert!(v.get_too_large());
        v.invoke_send();
        assert!(!controller.sending.get());
        assert_eq!(controller.draft.borrow().snapshot(&v)[0].len(), LIMIT - 1);
        v.invoke_remove_part(0);
        assert!(v.get_can_send());
        for i in 0..11 {
            controller.record(
                ui,
                "接收",
                Instant::now(),
                Ok(Receipt::text(format!("消息{i}"))),
            );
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
