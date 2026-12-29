//! 跨剪贴板隔离 UT：只测无窗口、无真实剪贴板依赖的纯文本与草稿准备逻辑。
use super::*;
use jchtools_ui::ClipPart;

mod controller;

// CC-01：配置不能带入密码或启动外部 Git helper。
#[test]
fn repository_and_credentials_are_separate() {
    for raw in [
        "https://example.org/a/b.git",
        "http://example.org/a/b.git",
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
        "file:///repo",
        "https://host",
        "https://host/",
        "https:///repo",
        "https://host/a?q=1",
        "https://host/a#branch",
        "some/host:repo",
        "git@host:",
    ] {
        assert!(address(raw).is_err());
    }
}

#[test]
fn testing_connection_requires_a_valid_non_empty_repository() {
    assert_eq!(test_repository(" \t "), Err("请填写仓库地址".into()));
    assert!(test_repository("https://secret@host/repo").is_err());
    assert_eq!(test_repository(" git@host:repo "), Ok("git@host:repo"));
}

// CC-02：反向选择、多字节字符边界以及粘贴后的光标。
#[test]
fn paste_replaces_only_selected_text() {
    assert_eq!(replace("一段原文", "行", 9, 3), ("一行文".to_owned(), 6));
    assert_eq!(replace("中A", "B", 3, 3), ("中BA".to_owned(), 4));
    assert_eq!(replace("中A", "## B", 3, 3), ("中## BA".to_owned(), 7));
    assert_eq!(replace("中A", "B", 2, -1), ("B中A".to_owned(), 1));
    assert_eq!(replace("中A", "B", i32::MAX, 3), ("中B".to_owned(), 4));
}

// CC-02/03：加入文件时保留字节快照；源文件后续变化或删除不回写已准备项，
// 且总量按 LIMIT 在准备时严格校验（超限拒绝）。不经真实剪贴板与接收端转换。
#[test]
fn file_snapshot_survives_source_changes() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("首个.txt");
    let second = root.path().join("第二个.txt");
    std::fs::write(&first, vec![b'a'; LIMIT - 1]).unwrap();
    std::fs::write(&second, b"b").unwrap();
    let files = || Input::Files(vec![first.clone(), second.clone()]).prepare();
    let items = files().unwrap();
    std::fs::write(&second, b"xx").unwrap();
    assert!(files().unwrap_err().contains("1 MB"));
    std::fs::remove_file(&first).unwrap();
    assert_eq!(items.len(), 2);
    assert!(
        matches!(&items[0], Item::File(name, bytes) if name == "首个.txt" && bytes.len() == LIMIT - 1)
    );
    assert!(matches!(&items[1], Item::File(name, bytes) if name == "第二个.txt" && bytes == b"b"));
}

#[test]
fn changing_repository_resumes_reception_but_saving_same_address_does_not() {
    let current = Settings {
        repository: "git@host:old".into(),
        paused: true,
        ..Settings::default()
    };
    let same = repository_settings(&current, " git@host:old ").unwrap();
    assert_eq!(receiver_label(&same), "已暂停自动接收");
    let changed = repository_settings(&current, " https://host/new ").unwrap();
    assert_eq!(changed.repository, "https://host/new");
    assert_eq!(receiver_label(&changed), "等待新内容");
    assert_eq!(
        receiver_label(&repository_settings(&current, "").unwrap()),
        "未配置仓库"
    );
    assert!(repository_settings(&current, "https://user:secret@host/path").is_err());
}

#[test]
fn configuration_only_reads_its_selected_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (path, settings) = configuration(Ok(dir.path().to_path_buf()));
    assert_eq!(settings.unwrap().repository, "");
    let path = path.unwrap();
    assert_eq!(path, dir.path().join("data/cross-clipboard/cross-clipboard.json"));
    std::fs::write(&path, b"not-json").unwrap();
    assert!(configuration(Ok(dir.path().to_path_buf()))
        .1
        .err()
        .unwrap()
        .contains("配置无效"));
    Settings {
        repository: "git@host:repo".into(),
        paused: true,
        ..Settings::default()
    }
    .save_configuration(&path)
    .unwrap();
    let stored = configuration(Ok(dir.path().to_path_buf())).1.unwrap();
    assert_eq!(
        (stored.repository.as_str(), stored.paused),
        ("git@host:repo", true)
    );
    assert_eq!(
        configuration(Err("无配置目录".into())).1.err().as_deref(),
        Some("无配置目录")
    );
}

#[test]
fn configuration_loads_legacy_repository_and_receipts_after_relocation() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("cross-clipboard.json");
    let fixture = Settings {
        repository: "git@host:legacy".into(),
        paused: true,
        received: [("repo".into(), "confirmed".into())].into(),
        pending: [("repo".into(), "unconfirmed".into())].into(),
        ..Settings::default()
    };
    fixture.save(&legacy).unwrap();
    let (path, loaded) = configuration(Ok(dir.path().to_owned()));
    assert_eq!(path.unwrap(), dir.path().join("data/cross-clipboard/cross-clipboard.json"));
    let loaded = loaded.unwrap();
    assert_eq!(loaded.repository, fixture.repository);
    assert!(loaded.paused);
    assert_eq!(loaded.received, fixture.received);
    assert_eq!(loaded.pending, fixture.pending);
    assert_eq!(Settings::load(&legacy).unwrap().pending, fixture.pending);
}

#[test]
fn failed_configuration_save_leaves_current_repository_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (path, stored) = configuration(Ok(dir.path().to_path_buf()));
    let current = RefCell::new(stored.unwrap());
    let new = || Settings {
        repository: "git@host:repo".into(),
        paused: true,
        ..Settings::default()
    };
    let invalid = Ok(dir.path().join("blocked").join("settings.json"));
    std::fs::write(dir.path().join("blocked"), b"not a directory").unwrap();
    assert!(save_configuration(&invalid, new())
        .map(|saved| current.replace(saved))
        .is_err());
    assert_eq!(receiver_label(&current.borrow()), "未配置仓库");
    current.replace(save_configuration(&path, new()).unwrap());
    assert_eq!(receiver_label(&current.borrow()), "已暂停自动接收");
    assert_eq!(
        Settings::load(&path.unwrap()).unwrap().repository,
        "git@host:repo"
    );
}

#[derive(Default)]
struct Editor {
    editing: Cell<i32>,
    draft: RefCell<SharedString>,
    rows: RefCell<Vec<ClipPart>>,
}

impl DraftView for Editor {
    fn get_editing(&self) -> i32 {
        self.editing.get()
    }
    fn get_draft(&self) -> SharedString {
        self.draft.borrow().clone()
    }
    fn set_editing(&self, index: i32) {
        self.editing.set(index);
    }
    fn set_draft(&self, text: SharedString) {
        self.draft.replace(text);
    }
    fn set_parts(&self, rows: Vec<ClipPart>) {
        self.rows.replace(rows);
    }
}

fn editor() -> Editor {
    Editor {
        editing: Cell::new(-1),
        ..Editor::default()
    }
}

fn texts(draft: &Draft, view: &Editor) -> Vec<String> {
    draft
        .snapshot(view)
        .into_iter()
        .map(|item| match &*item {
            Item::Text(text) => text.clone(),
            other => panic!("期望文字，实际 {other:?}"),
        })
        .collect()
}

#[test]
fn draft_snapshot_keeps_text_in_place_and_edits_survive_selection_changes() {
    let mut draft = Draft::default();
    let view = editor();
    draft.append(
        &view,
        vec![Item::Text("第一段".into()), Item::Text("第二段".into())],
    );
    draft.edit(&view, 0);
    assert_eq!(draft.set_text(&view, "修改".into(), 6), 6);
    assert_eq!(texts(&draft, &view), ["修改", "第二段"]);
    assert_eq!(draft.availability(&view, true, false, false), (15, true));

    draft.edit(&view, 1);
    assert_eq!(view.get_draft().as_str(), "第二段");
    view.set_draft("".into());
    assert_eq!(texts(&draft, &view), ["修改"]);
    draft.edit(&view, 1);
    assert_eq!(view.rows.borrow().len(), 1);

    view.set_draft("未保存的文字".into());
    assert_eq!(texts(&draft, &view), ["修改", "未保存的文字"]);
    draft.append(&view, vec![Item::Text("末尾".into())]);
    assert_eq!(texts(&draft, &view), ["修改", "未保存的文字", "末尾"]);
}

#[test]
fn draft_removal_preserves_surviving_editor_and_drops_deleted_contents() {
    let mut draft = Draft::default();
    let view = editor();
    draft.append(
        &view,
        ["甲", "乙", "丙"].map(|s| Item::Text(s.into())).into(),
    );
    draft.edit(&view, 1);
    view.set_draft("更新".into());
    draft.remove(&view, 99);
    draft.remove(&view, 2);
    draft.remove(&view, 0);
    assert_eq!(texts(&draft, &view), ["更新"]);
    assert_eq!(view.get_editing(), 0);
    draft.remove(&view, 0);
    assert!(draft.snapshot(&view).is_empty());
    assert!(view.get_draft().is_empty());
    draft.append(&view, vec![Item::Text("旧值".into())]);
    draft.edit(&view, 0);
    draft.clear(&view);
    assert!(draft.snapshot(&view).is_empty() && view.rows.borrow().is_empty());
}

#[test]
fn long_paste_replaces_selection_and_materializes_as_read_only_text() {
    let mut draft = Draft::default();
    let view = editor();
    let text = "字".repeat(EDIT_LIMIT / 3 + 1);
    assert_eq!(
        draft
            .complete_paste(&view, vec![Item::Text("短".into())], || unreachable!())
            .as_deref(),
        Some("短")
    );
    assert!(draft
        .complete_paste(&view, vec![Item::Text(text.clone())], || unreachable!())
        .is_none());
    assert_eq!(texts(&draft, &view), [text.clone()]);
    assert!(!view.rows.borrow()[0].editable);
    draft.edit(&view, 0);
    assert!(view.get_draft().is_empty());

    draft.set_text(&view, "甲乙丙".into(), 9);
    assert!(draft
        .complete_paste(&view, vec![Item::Text(text.clone())], || (3, 6))
        .is_none());
    assert_eq!(texts(&draft, &view), [text.clone(), format!("甲{text}丙")]);

    draft.append(&view, vec![Item::Text("待改".into())]);
    draft.edit(&view, 2);
    assert_eq!(draft.set_text(&view, text.clone(), 123), 0);
    assert_eq!(
        texts(&draft, &view),
        [text.clone(), format!("甲{text}丙"), text]
    );
}

#[test]
fn whitespace_and_empty_files_are_sendable_content() {
    let mut draft = Draft::default();
    let view = editor();
    view.set_draft(" \n ".into());
    assert_eq!(draft.availability(&view, true, false, false), (3, true));
    assert_eq!(texts(&draft, &view), [" \n "]);
    view.set_draft("".into());
    draft.append(&view, vec![Item::File("empty.txt".into(), Vec::new())]);
    assert_eq!(draft.availability(&view, true, false, false), (0, true));
    assert_eq!(&*draft.snapshot(&view)[0], &Item::File("empty.txt".into(), Vec::new()));
}

#[test]
fn binary_parts_count_toward_the_strict_limit_and_are_not_editable() {
    let mut draft = Draft::default();
    let view = editor();
    view.set_draft(" \n ".into());
    assert_eq!(draft.availability(&view, true, false, false), (3, true));
    draft.clear(&view);
    draft.complete_paste(
        &view,
        vec![
            Item::File("附件.txt".into(), vec![42; LIMIT - 1]),
            Item::Image(vec![42]),
        ],
        || unreachable!(),
    );
    assert_eq!(draft.availability(&view, true, false, false), (LIMIT, true));
    for (configured, preparing, sending) in [
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        assert_eq!(
            draft.availability(&view, configured, preparing, sending),
            (LIMIT, false)
        );
    }
    draft.edit(&view, 1);
    assert!(view.get_draft().is_empty());
    view.set_draft("x".into());
    assert_eq!(
        draft.availability(&view, true, false, false),
        (LIMIT + 1, false)
    );
    let rows = view.rows.borrow();
    assert_eq!(rows[0].preview.as_str(), "附件.txt");
    assert_eq!(rows[1].kind.as_str(), "图片");
    assert!(rows.iter().all(|row| !row.editable));
}

#[test]
fn paste_prefers_files_then_text_then_valid_png() {
    assert_eq!(
        Input::resolve_paste(
            Err::<(), _>("系统拒绝打开剪贴板"),
            |_| unreachable!(),
            |_| unreachable!(),
            |_| unreachable!(),
        ).and_then(Input::prepare),
        Err("剪贴板忙，请稍后重试".into()),
    );
    let files = vec![PathBuf::from("selected.txt")];
    assert!(matches!(
        Input::resolve_paste(Ok::<_, ()>(()), |_| Some(files.clone()), |_| unreachable!(), |_| unreachable!()),
        Ok(Input::Files(paths)) if paths == files
    ));
    let text = Input::resolve_paste(
        Ok::<_, ()>(()),
        |_| Some(Vec::new()),
        |_| Some("保留文本".into()),
        |_| unreachable!(),
    ).and_then(Input::prepare);
    assert_eq!(text, Ok(vec![Item::Text("保留文本".into())]));
    let png = Input::resolve_paste(
        Ok::<_, ()>(()),
        |_| None,
        |_| None,
        |_| Some(arboard::ImageData {
            width: 1,
            height: 1,
            bytes: std::borrow::Cow::Borrowed(&[25, 50, 75, 255]),
        }),
    ).and_then(Input::prepare).unwrap();
    let Item::Image(bytes) = &png[0] else {
        panic!("粘贴图片必须保留图像");
    };
    assert_eq!(
        image::load_from_memory(bytes)
            .unwrap()
            .to_rgba8()
            .get_pixel(0, 0)
            .0,
        [25, 50, 75, 255]
    );
    assert_eq!(
        Input::resolve_paste(
            Ok::<_, ()>(()),
            |_| None,
            |_| None,
            |_| None
        ).and_then(Input::prepare),
        Err("请先复制文字、图片或文件".into())
    );
}

#[test]
fn history_keeps_original_copy_text_and_collapses_consecutive_failures() {
    let mut records = VecDeque::new();
    let original = "第一段\n\t第二段";
    let receipt = Receipt::sent(&[
        Arc::new(Item::Text(original.into())),
        Arc::new(Item::Text("尾".into())),
    ]);
    assert_eq!(receipt.bytes, original.len() + "尾".len());
    assert_eq!(
        push_record(&mut records, "发送", 1, "01:02:03", 3, Ok(receipt)),
        Ok(format!(
            "01:02:03  发送成功，{} B",
            original.len() + "尾".len()
        ))
    );
    assert_eq!(records[0].row.summary.as_str(), "第一段  第二段  尾");
    assert_eq!(
        copy_record(
            records[0].clone(),
            #[cfg(windows)]
            |_| unreachable!(),
            |text| {
                assert_eq!(text, format!("{original}\n\n尾"));
                Ok(())
            }
        ),
        Ok(())
    );
    for i in 2..=3 {
        assert_eq!(
            push_record(
                &mut records,
                "发送",
                i,
                "01:02:03",
                2,
                Err("连接断开".into())
            ),
            Err("发送失败：连接断开".into())
        );
    }
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].at, 3);
    assert!(!records[0].row.can_copy);
    assert_eq!(
        copy_record(
            records[0].clone(),
            #[cfg(windows)]
            |_| unreachable!(),
            |_| unreachable!()
        ),
        Err("日志正文不再可用".into())
    );

    let receipt = Receipt::sent(&[Arc::new(Item::Image(vec![1, 2]))]);
    assert_eq!(receipt.summary, "已发送 1 项，接收端自动转文字");
    assert!(
        push_record(&mut records, "接收", 4, "01:02:04", 2, Ok(receipt))
            .unwrap()
            .ends_with("2 B，已写入剪贴板")
    );
    for i in 5..16 {
        push_record(
            &mut records,
            "发送",
            i,
            "01:02:05",
            1,
            Ok(Receipt::text(format!("{i}"))),
        )
        .unwrap();
    }
    let entries = latest_records(records.iter().rev());
    assert_eq!(
        entries.iter().map(|entry| entry.at).collect::<Vec<_>>(),
        (6..16).rev().collect::<Vec<_>>()
    );
}

#[cfg(windows)]
#[test]
fn multipart_log_keeps_all_warnings_and_the_remote_copy_target() {
    let row = ReceiveLog {
        id: "batch".into(),
        at: 123,
        time: "10:00:00".into(),
        result: "接收部分成功".into(),
        summary: "有效正文".into(),
        details: vec!["文件\n\"失败\"".repeat(900), "最后一项".into()],
        size: "12 B".into(),
        elapsed: "8 ms".into(),
        can_copy: true,
    };
    let json = serde_json::to_string(&row).unwrap();
    let (status, rows) = receive_logs(&[], |query| {
        if query == "clipboard:status" {
            return Ok(r#"{"status":"完成","error":"","entries":["batch"]}"#.into());
        }
        let offset = if query == "clipboard:log:batch" {
            0
        } else {
            query
                .strip_prefix("clipboard:log:batch@")
                .unwrap()
                .parse::<usize>()
                .unwrap()
        };
        let tail = &json[offset..];
        Ok(if tail.len() > 3000 {
            format!("+{}", &tail[..tail.floor_char_boundary(3000)])
        } else {
            format!("={tail}")
        })
    })
    .unwrap();
    let mut known = Vec::new();
    reconcile_remote(&mut known, &mut ReceiveStatus::default(), status, rows, "");
    assert_eq!(known.len(), 1);
    let entry = known.pop().unwrap();
    assert_eq!(entry.row.details.as_str(), row.details.join("\n"));
    assert!(entry.row.can_copy);
    copy_record(
        entry,
        |command| {
            assert_eq!(command, "clipboard:copy:batch");
            Ok(String::new())
        },
        |_| panic!("正文由接收端保留"),
    )
    .unwrap();
}

#[cfg(windows)]
#[test]
fn receiver_retries_unread_logs_prunes_expired_rows_and_protects_local_errors() {
    let row = |id: &str, at| ReceiveLog {
        id: id.into(),
        at,
        time: "12:34:56".into(),
        result: "接收成功".into(),
        summary: format!("第{id}条"),
        details: Vec::new(),
        size: "7 B".into(),
        elapsed: "1 ms".into(),
        can_copy: true,
    };
    let request = |query: &str| match query {
        "clipboard:status" => {
            Ok(r#"{"status":"正在接收","error":"暂不可用","entries":["old-1","old-2","old-3"]}"#.into())
        }
        "clipboard:log:old-2" => Ok("无效条目".into()),
        "clipboard:log:old-3" => serde_json::to_string(&row("old-3", 3)).map_err(|err| err.to_string()),
        _ => panic!("不应重复查询已知日志 {query}"),
    };
    assert_eq!(
        receive_logs(&[], |_| Err("无法启动".into())).err().as_deref(),
        Some("无法启动")
    );
    assert!(receive_logs(&[], |_| Ok("invalid".into())).is_err());
    let (status, rows) = receive_logs(&["old-1".into()], request).unwrap();
    let mut previous = ReceiveStatus::default();
    let mut known = Vec::new();
    assert_eq!(
        reconcile_remote(&mut known, &mut previous, status, rows, ""),
        RemoteUpdate {
            status: Some("正在接收"),
            error: Some("暂不可用"),
            history_changed: true,
        }
    );
    assert_eq!(previous.entries, ["old-3"]);
    assert_eq!(known[0].row.summary.as_str(), "第old-3条");
    let status = ReceiveStatus {
        entries: vec!["old-3".into(), "new-3".into()],
        ..ReceiveStatus::default()
    };
    assert_eq!(
        reconcile_remote(
            &mut known,
            &mut previous,
            status,
            vec![row("old-3", 3), row("new-3", 4)],
            "本地发送失败"
        ),
        RemoteUpdate {
            status: None,
            error: None,
            history_changed: true,
        }
    );
    assert_eq!(previous.entries, ["old-3", "new-3"]);
    assert_eq!(
        copy_record(
            known[1].clone(),
            |command| {
                assert_eq!(command, "clipboard:copy:new-3");
                Err("日志已过期".into())
            },
            |_| unreachable!()
        ),
        Err("日志已过期".into())
    );
    let status = ReceiveStatus {
        entries: vec!["new-3".into()],
        ..ReceiveStatus::default()
    };
    reconcile_remote(&mut known, &mut previous, status, Vec::new(), "");
    assert_eq!(
        known
            .iter()
            .filter_map(|entry| entry.remote.as_deref())
            .collect::<Vec<_>>(),
        ["new-3"]
    );
}
