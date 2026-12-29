#![allow(clippy::unwrap_used)]

use super::*;
use std::{
    cell::RefCell,
    fs::{File, OpenOptions},
    os::windows::fs::OpenOptionsExt,
    rc::Rc,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[test]
fn startup_path_failure_can_recover_in_the_same_worker() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let mut first = true;
    let mut handler = None;
    let receiver = Receiver::start_with(
        move || {
            if std::mem::take(&mut first) {
                Err("配置目录暂不可用".into())
            } else {
                Ok(path.clone())
            }
        },
        |exit| {
            handler = Some(exit);
            Ok(())
        },
    )
    .unwrap();
    wait_until(|| receiver.status().error == "配置目录暂不可用");
    receiver.reload().unwrap();
    assert!(receiver.status().error.is_empty());
    assert_eq!(receiver.status().status, "未配置仓库");
    handler.unwrap().handle(Phase::Stop).unwrap();
}

#[test]
fn receiver_shutdown_disables_clipboard_and_stops_the_worker() {
    struct Lifetime(mpsc::Sender<()>);
    impl Drop for Lifetime {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    Settings {
        paused: true,
        ..Settings::default()
    }
    .save(&path)
    .unwrap();
    let (released, stopped) = mpsc::channel();
    let mut handler = None;
    let receiver = Receiver::start_with(
        move || Ok(path.clone()),
        |exit| {
        handler = Some(exit);
        Ok(Lifetime(released))
    },
    )
    .unwrap();
    let exit = handler.unwrap();

    wait_until(|| receiver.status().status == "未配置仓库");
    assert!(exit.handle(Phase::Prepare).unwrap().is_empty());
    lock(&receiver.view).jobs = 1;
    assert_eq!(exit.handle(Phase::Prepare).unwrap(), ["跨机剪贴板接收"]);
    lock(&receiver.view).jobs = 0;
    exit.handle(Phase::Cancel).unwrap();
    receiver.reload().unwrap();
    exit.handle(Phase::Stop).unwrap();
    stopped.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(*lock(&receiver.closed));
}

#[test]
fn in_flight_delivery_is_cancelled_only_when_a_different_remote_revision_is_confirmed() {
    let active = Arc::new(AtomicBool::new(false));
    let delivery = || Some(("old".to_owned(), Arc::clone(&active)));
    let commit = Mutex::new(false);
    assert_eq!(
        check_items(
            delivery(),
            &commit,
            || Ok(Some("old".into())),
            || panic!("same revision")
        )
        .unwrap(),
        None,
    );
    assert_eq!(
        check_items(
            delivery(),
            &commit,
            || Err("无法检查专用分支".into()),
            || panic!("probe failed")
        )
        .unwrap_err(),
        "无法检查专用分支",
    );
    assert!(!active.load(Ordering::Acquire));
    assert_eq!(
        check_items(
            delivery(),
            &commit,
            || Ok(Some("new".into())),
            || {
                assert!(active.load(Ordering::Acquire));
                Ok(Some(("new".into(), Ok(vec![Item::Text("新正文".into())]))))
            }
        )
        .unwrap(),
        Some(("new".into(), Ok(vec![Item::Text("新正文".into())]))),
    );
}

#[test]
fn pause_then_resume_invalidates_an_earlier_configuration_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let mut active = Settings {
        repository: "git@host:repo".into(),
        ..Settings::default()
    };
    active.save_configuration(&path).unwrap();
    let (mut receiver, _) = loop_with(path.clone(), Arc::default());
    receiver.refresh().unwrap();
    let before = receiver.generation;
    let old = Arc::clone(&receiver.cancel);
    active.paused = true;
    active.save_configuration(&path).unwrap();
    active.paused = false;
    active.save_configuration(&path).unwrap();
    receiver.refresh().unwrap();
    assert_ne!(receiver.generation, before);
    assert!(old.load(Ordering::Acquire));
    assert!(!receiver.settings.paused);
    assert!(!receiver.cancel.load(Ordering::Acquire));
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for receiver");
        thread::sleep(Duration::from_millis(5));
    }
}

fn deliver(
    path: &Path,
    repository: &str,
    id: &str,
    items: Vec<Item>,
    cancel: &AtomicBool,
    closed: &Mutex<bool>,
) -> Result<Receipt, String> {
    super::deliver(path, (repository, 0), id, items, cancel, closed, &Mutex::default())
}

fn loop_with(path: PathBuf, view: Arc<Mutex<View>>) -> (Loop, mpsc::Sender<Event>) {
    let (events, _queue) = mpsc::channel();
    let sender = events.clone();
    (
        Loop {
            events,
            view,
            closed: Arc::new(Mutex::new(false)),
            path,
            resolve_path: None,
            settings: Settings::default(),
            rejected: None,
            failed_writes: Arc::default(),
            reading: false,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            delivery: None,
            next: None,
        },
        sender,
    )
}

fn spawn_loop(
    mut lp: Loop,
) -> (
    mpsc::Sender<Event>,
    Arc<Mutex<View>>,
    Arc<Mutex<bool>>,
    thread::JoinHandle<()>,
) {
    let (events, queue) = mpsc::channel();
    lp.events = events.clone();
    let view = Arc::clone(&lp.view);
    let closed = Arc::clone(&lp.closed);
    let handle = thread::spawn(move || lp.run(&queue));
    (events, view, closed, handle)
}

fn stop_loop(
    events: mpsc::Sender<Event>,
    closed: Arc<Mutex<bool>>,
    handle: thread::JoinHandle<()>,
) {
    *lock(&closed) = true;
    let _ = events.send(Event::Stop);
    drop(events);
    handle.join().unwrap();
}

#[test]
fn view_record_success_summarizes_and_failure_deduplicates() {
    let mut view = View::default();
    let text = format!("{}\r\n\t{}", "x".repeat(48), "y".repeat(20));
    view.record(
        Instant::now(),
        Ok(Received {
            text: text.clone(),
            warnings: vec!["w1".into(), "w2".into()],
        }),
    );
    assert!(view.status.contains("接收部分成功"));
    assert!(view.status.contains(&format!("{} B", text.len())));
    assert_eq!(view.error, "w1；w2");
    let front = view.records.front().unwrap();
    assert_eq!(front.row.id, format!("{}-1", view.instance));
    assert_eq!(front.row.details, ["w1", "w2"]);
    assert_eq!(front.row.summary, format!("{}  ", "x".repeat(48)));
    assert_eq!(front.row.size, format!("{} B", text.len()));
    assert!(front.row.can_copy);
    assert_eq!(
        front.body.as_ref().map(|body| body.as_str()),
        Some(text.as_str())
    );

    view.record(Instant::now(), Err("boom".into()));
    view.record(Instant::now(), Err("boom".into()));
    assert_eq!(view.records.len(), 2);
    assert_eq!(view.records.front().unwrap().row.summary, "boom");
    assert_eq!(view.records.front().unwrap().row.id, format!("{}-3", view.instance));
    assert_eq!(view.status, "本轮接收结束，未写入剪贴板");
    assert!(!view.records.front().unwrap().row.can_copy);
    assert_eq!(view.error, "接收失败：boom");

    view.record(Instant::now(), Err("other".into()));
    assert_eq!(view.records.len(), 3);
    assert_eq!(view.records.front().unwrap().row.summary, "other");
}

#[test]
fn view_record_keeps_only_newest_ten() {
    let mut view = View::default();
    for index in 1..=12u64 {
        view.record(
            Instant::now(),
            Ok(Received {
                text: index.to_string(),
                warnings: Vec::new(),
            }),
        );
    }
    assert_eq!(view.records.len(), 10);
    assert_eq!(view.records.front().unwrap().row.id, format!("{}-12", view.instance));
    assert_eq!(view.records.back().unwrap().row.id, format!("{}-3", view.instance));
}

#[test]
fn receiver_status_log_and_copy_use_recorded_bodies() {
    let view = Arc::new(Mutex::new(View::default()));
    {
        let mut guard = lock(&view);
        guard.record(
            Instant::now(),
            Ok(Received {
                text: "可复制正文".into(),
                warnings: Vec::new(),
            }),
        );
        guard.record(Instant::now(), Err("失败正文不可复制".into()));
    }
    let (events, queue) = mpsc::channel();
    let receiver = Receiver {
        events,
        view: Arc::clone(&view),
        closed: Arc::new(Mutex::new(false)),
    };
    let status = receiver.status();
    let instance = lock(&view).instance.clone();
    let failed = format!("{instance}-2");
    let good = format!("{instance}-1");
    assert_eq!(status.entries, [failed.clone(), good.clone()]);
    assert!(status.error.contains("失败正文不可复制"));
    let row: ReceiveLog = serde_json::from_str(&receiver.log(&good).unwrap()).unwrap();
    assert_eq!(row.summary, "可复制正文");
    assert!(row.can_copy);
    assert!(receiver.log("old-instance-1").is_err());

    crate::script_clipboard(vec![crate::ClipboardScript::Written]);
    receiver.copy(&good).unwrap();
    assert_eq!(crate::clipboard_last_text(), "可复制正文");
    // 失败记录没有保留正文，不能复制。
    assert_eq!(receiver.copy(&failed).err().unwrap(), "日志内容已失效");
    assert_eq!(receiver.copy("old-instance-1").err().unwrap(), "日志内容已失效");
    assert_eq!(crate::clipboard_calls(), 1);
    drop(queue);
    assert_eq!(receiver.reload().err().unwrap(), "剪贴板接收已停止");
}

#[test]
fn poisoned_mutex_lock_recovers_inner_value() {
    let value = Arc::new(Mutex::new(41));
    let clone = Arc::clone(&value);
    let _ = thread::spawn(move || {
        let _guard = clone.lock().unwrap();
        panic!("poison the mutex");
    })
    .join();
    assert_eq!(*lock(&value), 41);
}

#[test]
fn deliver_writes_and_records_progress_only_for_the_current_repository() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let settings = Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    };
    settings.save_configuration(&path).unwrap();
    let settings = Settings::load(&path).unwrap();
    let closed = Mutex::new(false);
    let receive = |snapshot: &Settings, text: &str| {
        super::deliver(
            &path,
            (&snapshot.repository, snapshot.revision),
            "oid-7",
            vec![Item::Text(text.into())],
            &AtomicBool::new(false),
            &closed,
            &Mutex::default(),
        )
    };

    crate::script_clipboard(vec![crate::ClipboardScript::Written]);
    let Receipt::Written(received) = receive(&settings, "你好").unwrap() else {
        panic!("最新消息未写入剪贴板");
    };
    assert_eq!(received.text, "你好");
    assert!(received.warnings.is_empty());
    let saved = Settings::load(&path).unwrap();
    assert_eq!(
        saved.received.get(&saved.key()).map(String::as_str),
        Some("oid-7")
    );
    assert_eq!(crate::clipboard_last_text(), "你好");

    // 同仓库重复检查不写入；切换仓库后，只有新配置的接收任务可交付同一编号。
    crate::script_clipboard(vec![crate::ClipboardScript::Written]);
    assert!(matches!(
        receive(&settings, "你好"),
        Ok(Receipt::AlreadyReceived)
    ));
    assert_eq!(crate::clipboard_calls(), 0);

    Settings {
        repository: "repo-y".into(),
        ..Settings::default()
    }
    .save_configuration(&path)
    .unwrap();
    let another = Settings::load(&path).unwrap();
    assert_eq!(
        receive(&settings, "旧仓库正文").err().as_deref(),
        Some("已取消接收")
    );
    assert_eq!(crate::clipboard_calls(), 0);
    let Receipt::Written(received) = receive(&another, "新仓库正文").unwrap() else {
        panic!("新仓库的消息未写入剪贴板");
    };
    assert_eq!(received.text, "新仓库正文");
    assert_eq!(crate::clipboard_last_text(), "新仓库正文");
    assert_eq!(crate::clipboard_calls(), 1);
    let saved = Settings::load(&path).unwrap();
    for key in [settings.key(), another.key()] {
        assert_eq!(saved.received.get(&key).map(String::as_str), Some("oid-7"));
    }
}

#[test]
fn configuration_save_waits_for_readable_progress_before_merging_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let mut edit = Settings {
        repository: "repo".into(),
        ..Settings::default()
    };
    let mut latest = edit.clone();
    latest.revision = 7;
    latest.received.insert(latest.key(), "received".into());
    latest.pending.insert(latest.key(), "pending".into());
    latest.save(&path).unwrap();
    edit.paused = true;

    // 禁止读取但允许替换，旧实现会把界面中的过期进度写回磁盘。
    let guard = OpenOptions::new()
        .read(true)
        .share_mode(0x6) // FILE_SHARE_WRITE | FILE_SHARE_DELETE
        .open(&path)
        .unwrap();
    let error = edit.save_configuration(&path).unwrap_err();
    assert!(
        error.contains("无法读取剪贴板配置") && error.contains("重试"),
        "{error}"
    );
    drop(guard);
    let unchanged = Settings::load(&path).unwrap();
    assert!(!unchanged.paused);
    assert_eq!(unchanged.revision, 7);
    assert_eq!(unchanged.received, latest.received);
    assert_eq!(unchanged.pending, latest.pending);

    edit.save_configuration(&path).unwrap();
    let merged = Settings::load(&path).unwrap();
    assert!(merged.paused);
    assert_eq!(merged.revision, 8);
    assert_eq!(merged.received, latest.received);
    assert_eq!(merged.pending, latest.pending);
}

fn deny_progress_replacement(path: &Path) -> File {
    // 允许读取配置，但禁止原子替换，模拟接收进度暂时无法保存。
    OpenOptions::new()
        .read(true)
        .share_mode(0x3) // FILE_SHARE_READ | FILE_SHARE_WRITE
        .open(path)
        .unwrap()
}

#[test]
fn deliver_waits_for_progress_storage_before_touching_clipboard() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let settings = Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    };
    settings.save(&path).unwrap();
    let busy = deny_progress_replacement(&path);
    let closed = Mutex::new(false);
    let deliver_latest = || {
        deliver(
            &path,
            "repo-x",
            "oid-new",
            vec![Item::Text("最新消息".into())],
            &AtomicBool::new(false),
            &closed,
        )
    };

    crate::script_clipboard(vec![crate::ClipboardScript::Written]);
    assert!(deliver_latest().is_err());
    assert_eq!(crate::clipboard_calls(), 0);

    drop(busy);
    assert!(matches!(deliver_latest(), Ok(Receipt::Written(_))));
    assert_eq!(crate::clipboard_calls(), 1);
    assert_eq!(crate::clipboard_last_text(), "最新消息");
}

#[test]
fn deliver_does_not_replay_when_clipboard_write_succeeds_but_confirmation_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let mut settings = Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    };
    let key = settings.key();
    settings.received.insert(key.clone(), "old".into());
    settings.save(&path).unwrap();
    let closed = Mutex::new(false);
    let receive = |id: &str| {
        deliver(
            &path,
            "repo-x",
            id,
            vec![Item::Text(id.into())],
            &AtomicBool::new(false),
            &closed,
        )
    };

    let busy = Rc::new(RefCell::new(None));
    let hold = Rc::clone(&busy);
    let progress = path.clone();
    crate::script_clipboard(vec![crate::ClipboardScript::Callback(Box::new(move || {
        let prepared = Settings::load(&progress).unwrap();
        assert_eq!(prepared.pending.get(&key).map(String::as_str), Some("unknown"));
        assert_eq!(prepared.received.get(&key).map(String::as_str), Some("old"));
        hold.replace(Some(deny_progress_replacement(&progress)));
        crate::ClipboardAttempt::Written
    }))]);

    let Ok(Receipt::Written(received)) = receive("unknown") else {
        panic!("剪贴板已写入，应报告复制成功");
    };
    assert!(received.warnings[0].contains("无法保存接收结果"));
    drop(busy);

    // 重启后既跳过结果不明的消息，也保留旧版配置里的已接收进度。
    crate::script_clipboard(vec![crate::ClipboardScript::Written]);
    assert!(matches!(receive("unknown"), Ok(Receipt::Interrupted)));
    assert!(matches!(receive("old"), Ok(Receipt::AlreadyReceived)));
    assert_eq!(crate::clipboard_calls(), 0);
    assert!(matches!(receive("resend"), Ok(Receipt::Written(_))));
    assert_eq!(crate::clipboard_last_text(), "resend");
}

#[test]
fn deliver_retries_known_failure_even_when_rollback_cannot_be_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    }
    .save(&path)
    .unwrap();
    let closed = Mutex::new(false);
    let failed = FailedWrites::default();
    let receive = || {
        super::deliver(
            &path,
            ("repo-x", 0),
            "retry",
            vec![Item::Text("重试的正文".into())],
            &AtomicBool::new(false),
            &closed,
            &failed,
        )
    };

    let busy = Rc::new(RefCell::new(None));
    let hold = Rc::clone(&busy);
    let progress = path.clone();
    let mut script = vec![];
    for _ in 0..3 {
        script.push(crate::ClipboardScript::WriteFailed(arboard::Error::ClipboardOccupied, false));
    }
    script.push(crate::ClipboardScript::Callback(Box::new(move || {
        hold.replace(Some(deny_progress_replacement(&progress)));
        crate::ClipboardAttempt::Failed("write_clipboard", arboard::Error::ClipboardOccupied)
    })));
    crate::script_clipboard(script);
    assert_eq!(receive().err().as_deref(), Some("剪贴板被占用，请稍后重试"));
    assert_eq!(crate::clipboard_calls(), 4);

    drop(busy);
    crate::script_clipboard(vec![crate::ClipboardScript::Written]);
    assert!(matches!(receive(), Ok(Receipt::Written(_))));
    assert_eq!(crate::clipboard_last_text(), "重试的正文");
}

#[test]
fn deliver_cancellation_before_write_leaves_same_message_eligible_after_resuming() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    }
    .save(&path)
    .unwrap();
    let closed = Mutex::new(false);
    let receive = |cancel: &AtomicBool| {
        deliver(
            &path,
            "repo-x",
            "retry",
            vec![Item::Text("取消后仍可接收".into())],
            cancel,
            &closed,
        )
    };
    crate::script_clipboard(vec![crate::ClipboardScript::BeforeWriteCancelled]);
    assert_eq!(receive(&AtomicBool::new(false)).err().as_deref(), Some("已取消接收"));
    crate::script_clipboard(vec![crate::ClipboardScript::Written]);
    assert!(matches!(receive(&AtomicBool::new(false)), Ok(Receipt::Written(_))));
    assert_eq!(crate::clipboard_last_text(), "取消后仍可接收");
}

#[test]
fn cancelling_a_new_delivery_keeps_the_previous_unconfirmed_message_from_replaying() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let mut settings = Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    };
    let key = settings.key();
    settings.pending.insert(key, "unknown".into());
    settings.save(&path).unwrap();

    let closed = Mutex::new(false);
    let receive = |id: &str| {
        deliver(
            &path,
            "repo-x",
            id,
            vec![Item::Text(id.into())],
            &AtomicBool::new(false),
            &closed,
        )
    };
    crate::script_clipboard(vec![crate::ClipboardScript::BeforeWriteCancelled]);
    assert_eq!(receive("new").err().as_deref(), Some("已取消接收"));

    crate::script_clipboard(vec![crate::ClipboardScript::Written]);
    assert!(matches!(receive("unknown"), Ok(Receipt::Interrupted)));
    assert_eq!(crate::clipboard_calls(), 0, "旧消息不得再次写入剪贴板");
    assert!(matches!(receive("new"), Ok(Receipt::Written(_))));
    assert_eq!(crate::clipboard_last_text(), "new");
}

#[test]
fn deliver_rejects_cancelled_warnings_only_paused_and_mismatched_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let closed = Mutex::new(false);
    Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    }
    .save(&path)
    .unwrap();

    assert_eq!(
        deliver(
            &path,
            "repo-x",
            "oid",
            vec![Item::Text("正文".into())],
            &AtomicBool::new(true),
            &closed,
        )
        .err()
        .unwrap(),
        "已取消剪贴板转换"
    );
    assert!(matches!(
        deliver(
            &path,
            "repo-x",
            "oid",
            vec![Item::Image(vec![1])],
            &AtomicBool::new(false),
            &closed,
        ),
        Ok(Receipt::Rejected(details)) if details == ["剪贴板图片：不是有效的 PNG 图片"]
    ));
    assert_eq!(
        deliver(
            &path,
            "someone-else",
            "oid",
            vec![Item::Text("正文".into())],
            &AtomicBool::new(false),
            &closed,
        )
        .err()
        .unwrap(),
        "已取消接收"
    );
    assert!(matches!(
        deliver(
            &path,
            "repo-x",
            "oid",
            vec![Item::Text(String::new())],
            &AtomicBool::new(false),
            &closed,
        ),
        Ok(Receipt::Rejected(details)) if details == ["没有可写入的文字或包含空字符，原剪贴板未改动"]
    ));

    let mut paused = Settings::load(&path).unwrap();
    paused.paused = true;
    paused.save(&path).unwrap();
    assert_eq!(
        deliver(
            &path,
            "repo-x",
            "oid",
            vec![Item::Text("正文".into())],
            &AtomicBool::new(false),
            &closed,
        )
        .err()
        .unwrap(),
        "已取消接收"
    );
}

#[test]
fn deliver_propagates_unreadable_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    std::fs::write(&path, b"garbage").unwrap();
    let error = deliver(
        &path,
        "repo-x",
        "oid",
        vec![Item::Text("正文".into())],
        &AtomicBool::new(false),
        &Mutex::new(false),
    )
    .err()
    .unwrap();
    assert!(error.contains("剪贴板配置无效"), "{error}");
}

#[test]
fn refresh_warns_to_resend_after_interrupted_clipboard_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let settings = Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    };
    let key = settings.key();
    let mut on_disk = serde_json::to_value(settings).unwrap();
    on_disk["received"] = serde_json::json!({(&key): "confirmed"});
    on_disk["pending"] = serde_json::json!({(&key): "interrupted"});
    std::fs::write(&path, serde_json::to_vec(&on_disk).unwrap()).unwrap();

    let view = Arc::new(Mutex::new(View::default()));
    let (mut lp, _sender) = loop_with(path, Arc::clone(&view));
    let _ = lp.refresh();
    let view = lock(&view);
    assert!(view.status.contains("重发"));
    assert!(view.error.contains("未自动重试"));
}

#[test]
fn startup_read_failure_retries_and_recovers_without_a_configuration_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let view = Arc::new(Mutex::new(View::default()));
    let (mut lp, _) = loop_with(path.clone(), view.clone());
    std::fs::create_dir(&path).unwrap();
    assert!(lp.refresh().is_err());
    assert!(lp.next.is_some());
    assert!(lock(&view)
        .configuration_error
        .as_deref()
        .unwrap()
        .contains("无法读取剪贴板配置"));
    std::fs::remove_dir(&path).unwrap();
    lp.refresh().unwrap();
    assert!(lp.next.is_none());
    assert!(lock(&view).configuration_error.is_none());
    assert!(lock(&view).error.is_empty());

    let paused = Settings {
        repository: "repo".into(),
        paused: true,
        ..Settings::default()
    };
    paused.save(&path).unwrap();
    lp.refresh().unwrap();
    lock(&view).error = "交付失败".into();
    std::fs::write(&path, b"broken").unwrap();
    assert!(lp.refresh().is_err());
    paused.save(&path).unwrap();
    lp.refresh().unwrap();
    assert_eq!(lock(&view).error, "交付失败");
    assert!(lp.next.is_some());
}

#[test]
fn refresh_adopts_repository_changes_and_reports_load_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let view = Arc::new(Mutex::new(View::default()));
    let (mut lp, _sender) = loop_with(path.clone(), Arc::clone(&view));
    let first_cancel = Arc::clone(&lp.cancel);

    let _ = lp.refresh();
    assert_eq!(lp.generation, 0);
    assert!(lp.next.is_none());
    assert_eq!(lock(&view).status, "未配置仓库");

    Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    }
    .save(&path)
    .unwrap();
    lock(&view).error = "stale".into();
    let _ = lp.refresh();
    assert_eq!(lp.generation, 1);
    assert!(lp.next.is_some());
    assert!(first_cancel.load(Ordering::Acquire));
    assert_eq!(lock(&view).status, "等待新内容");
    assert_eq!(lock(&view).error, "");

    // 相同配置不重复 adopted。
    let _ = lp.refresh();
    assert_eq!(lp.generation, 1);

    let mut changed = Settings::load(&path).unwrap();
    changed.paused = true;
    changed.save(&path).unwrap();
    let _ = lp.refresh();
    assert_eq!(lp.generation, 2);
    assert!(lp.next.is_some());
    assert_eq!(lock(&view).status, "已暂停自动接收");

    Settings::default().save(&path).unwrap();
    let _ = lp.refresh();
    assert_eq!(lock(&view).status, "未配置仓库");

    std::fs::write(&path, b"garbage").unwrap();
    let generation = lp.generation;
    let _ = lp.refresh();
    assert_eq!(lp.generation, generation);
    assert!(lock(&view)
        .configuration_error
        .as_deref()
        .unwrap()
        .contains("剪贴板配置无效"));

    *lock(&lp.closed) = true;
    Settings {
        repository: "repo-y".into(),
        ..Settings::default()
    }
    .save(&path)
    .unwrap();
    let _ = lp.refresh();
    assert_eq!(lp.generation, generation);
    assert_eq!(lp.settings.repository, "");
}

#[test]
fn cancel_delivery_drops_and_cancels_the_active_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let view = Arc::new(Mutex::new(View::default()));
    let (mut lp, _sender) = loop_with(dir.path().join("cross.json"), view);
    let cancel = Arc::new(AtomicBool::new(false));
    lp.delivery = Some(Delivery {
        oid: "oid".into(),
        cancel: Arc::clone(&cancel),
    });
    lp.cancel_delivery();
    assert!(lp.delivery.is_none());
    assert!(cancel.load(Ordering::Acquire));
}

#[test]
fn run_loop_records_checked_and_delivered_events_then_stops() {
    let dir = tempfile::tempdir().unwrap();
    let view = Arc::new(Mutex::new(View::default()));
    lock(&view).error = "接收失败：旧错误".into();
    let (mut lp, _sender) = loop_with(dir.path().join("cross.json"), Arc::clone(&view));
    let delivery_cancel = Arc::new(AtomicBool::new(false));
    lp.delivery = Some(Delivery {
        oid: "oid-1".into(),
        cancel: Arc::clone(&delivery_cancel),
    });
    let (events, view, closed, handle) = spawn_loop(lp);

    // 过期世代只递减作业计数，不改变视图。
    lock(&view).jobs = 1;
    events
        .send(Event::Checked(99, Instant::now(), Ok(None)))
        .unwrap();
    wait_until(|| lock(&view).jobs == 0);
    assert_eq!(lock(&view).error, "接收失败：旧错误");

    lock(&view).jobs = 1;
    events
        .send(Event::Checked(0, Instant::now(), Err("boom".into())))
        .unwrap();
    wait_until(|| {
        let view = lock(&view);
        view.records.len() == 1 && view.jobs == 0
    });

    lock(&view).jobs = 1;
    events
        .send(Event::Checked(0, Instant::now(), Ok(None)))
        .unwrap();
    wait_until(|| lock(&view).jobs == 0 && lock(&view).error.is_empty());
    assert_eq!(lock(&view).records.len(), 1);

    lock(&view).jobs = 1;
    events
        .send(Event::Delivered(
            0,
            Instant::now(),
            "oid-1".into(),
            Ok(Receipt::Written(Received {
                text: "hi".into(),
                warnings: Vec::new(),
            })),
        ))
        .unwrap();
    wait_until(|| {
        let view = lock(&view);
        view.records.len() == 2 && view.jobs == 0
    });
    assert_eq!(lock(&view).records.front().unwrap().row.result, "接收成功");

    // 不匹配的 oid 不记录，delivery 已被上一条成功清除后再次发送也被忽略。
    lock(&view).jobs = 1;
    events
        .send(Event::Delivered(
            0,
            Instant::now(),
            "oid-1".into(),
            Err("late".into()),
        ))
        .unwrap();
    wait_until(|| lock(&view).jobs == 0);

    stop_loop(events, closed, handle);
    assert_eq!(lock(&view).records.len(), 2);
}

#[test]
fn run_loop_ignores_delivered_for_a_different_oid() {
    let dir = tempfile::tempdir().unwrap();
    let view = Arc::new(Mutex::new(View::default()));
    let (mut lp, _sender) = loop_with(dir.path().join("cross.json"), Arc::clone(&view));
    lp.delivery = Some(Delivery {
        oid: "wanted".into(),
        cancel: Arc::new(AtomicBool::new(false)),
    });
    let (events, view, closed, handle) = spawn_loop(lp);
    lock(&view).jobs = 1;
    events
        .send(Event::Delivered(
            0,
            Instant::now(),
            "other".into(),
            Ok(Receipt::Written(Received {
                text: "late".into(),
                warnings: Vec::new(),
            })),
        ))
        .unwrap();
    wait_until(|| lock(&view).jobs == 0);
    stop_loop(events, closed, handle);
    assert!(lock(&view).records.is_empty());
}

#[test]
fn run_loop_timeout_with_empty_repository_skips_network_work() {
    let dir = tempfile::tempdir().unwrap();
    let view = Arc::new(Mutex::new(View::default()));
    let (mut lp, _sender) = loop_with(dir.path().join("cross.json"), Arc::clone(&view));
    lp.next = Some(Instant::now());
    let (events, view, closed, handle) = spawn_loop(lp);
    let (applied, confirmation) = mpsc::sync_channel(1);
    events.send(Event::Reload(applied)).unwrap();
    confirmation.recv().unwrap().unwrap();
    let view = lock(&view);
    assert_eq!(view.status, "未配置仓库");
    assert_eq!(view.jobs, 0);
    assert!(view.records.is_empty());
    drop(view);
    stop_loop(events, closed, handle);
}

#[test]
fn run_loop_reload_adopts_repository_and_checks_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    let view = Arc::new(Mutex::new(View::default()));
    let (lp, _sender) = loop_with(path.clone(), Arc::clone(&view));
    let (events, view, closed, handle) = spawn_loop(lp);
    Settings {
        repository: "r".into(),
        ..Settings::default()
    }
    .save_configuration(&path)
    .unwrap();
    let (applied, confirmation) = mpsc::sync_channel(1);
    events.send(Event::Reload(applied)).unwrap();
    confirmation.recv().unwrap().unwrap();
    wait_until(|| !lock(&view).records.is_empty());
    stop_loop(events, closed, handle);

    let view = lock(&view);
    let row = &view.records.front().unwrap().row;
    assert_eq!(view.status, "本轮接收结束，未写入剪贴板");
    assert_eq!(row.result, "接收失败");
    assert!(row.summary.contains("请输入 Git 仓库地址"), "{}", row.summary);
    assert!(!row.can_copy);
}

#[test]
fn run_loop_checked_payload_is_delivered_in_background() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cross.json");
    Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    }
    .save(&path)
    .unwrap();
    let view = Arc::new(Mutex::new(View::default()));
    let (mut lp, _sender) = loop_with(path, Arc::clone(&view));
    lp.settings = Settings {
        repository: "repo-x".into(),
        ..Settings::default()
    };
    let (events, view, closed, handle) = spawn_loop(lp);
    lock(&view).jobs = 1;
    events
        .send(Event::Checked(
            0,
            Instant::now(),
            Ok(Some(("oid-9".into(), Ok(vec![Item::Text("后台正文".into())])))),
        ))
        .unwrap();
    wait_until(|| {
        let guard = lock(&view);
        guard
            .records
            .front()
            .is_some_and(|record| record.row.result == "接收成功")
    });
    assert_eq!(lock(&view).records.front().unwrap().row.summary, "后台正文");
    stop_loop(events, closed, handle);
}
