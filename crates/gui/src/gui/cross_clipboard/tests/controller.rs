use super::*;
use slint::Model;

#[test]
fn unavailable_tray_leaves_draft_recoverable_and_exit_cancels_deferred_drop() {
    let ui = crate::gui::model_fixture::model();
    ui.set_active_page(PageKey::CrossClipboard);
    let controller =
        ClipboardController::new(&ui, Err("配置目录不可用".into()), SlintRuntime::new(&ui));
    let clip = ui.clip();
    controller.replace_selection(&ui, "尚未发送", 0, 0);
    controller.to_tray(&ui);
    assert!(clip.get_error().contains("请使用普通最小化"));
    assert_eq!(clip.get_draft(), "尚未发送");
    controller.drop_file(Path::new("未开始处理的附件.txt"));
    assert!(controller.active());
    controller.stop_for_exit();
    assert!(!controller.active());
    assert_eq!(clip.get_draft(), "尚未发送");
}

#[derive(Default)]
struct Transport {
    paste: VecDeque<Result<Input, String>>,
    send: VecDeque<Result<(), String>>,
    check: VecDeque<Result<(), String>>,
    copy: VecDeque<Result<(), String>>,
    sent: Vec<(String, Vec<Item>)>,
    copied: Vec<String>,
    #[cfg(windows)]
    attach: VecDeque<Result<String, String>>,
    #[cfg(windows)]
    endpoint: VecDeque<(&'static str, Result<String, String>)>,
}

impl Backend for Arc<Mutex<Transport>> {
    fn paste(&self) -> Result<Input, String> {
        self.lock()
            .unwrap()
            .paste
            .pop_front()
            .expect("测试必须为粘贴提供响应")
    }
    fn send(&self, repo: &str, items: &[Arc<Item>], token: &AtomicBool) -> Result<(), String> {
        if token.load(Ordering::Acquire) {
            return Err("任务已取消".into());
        }
        let mut io = self.lock().unwrap();
        io.sent.push((
            repo.into(),
            items.iter().map(|item| item.as_ref().clone()).collect(),
        ));
        io.send.pop_front().expect("测试必须为发送提供响应")
    }
    fn check(&self, _: &str, token: &AtomicBool) -> Result<(), String> {
        if token.load(Ordering::Acquire) {
            return Err("测试已取消".into());
        }
        self.lock()
            .unwrap()
            .check
            .pop_front()
            .expect("测试必须为连接测试提供响应")
    }
    fn copy(&self, text: &str, cancel: &AtomicBool, closed: &Mutex<bool>) -> Result<(), String> {
        if *closed.lock().unwrap() || cancel.load(Ordering::Acquire) {
            return Err("已禁止写入".into());
        }
        let mut io = self.lock().unwrap();
        let result = io.copy.pop_front().expect("测试必须为复制提供响应");
        if result.is_ok() {
            io.copied.push(text.into());
        }
        result
    }
    #[cfg(windows)]
    fn activate_receiver(&self) -> Result<String, String> {
        self.lock()
            .unwrap()
            .attach
            .pop_front()
            .expect("测试必须为接收器装配提供响应")
    }
    #[cfg(windows)]
    fn request_receiver(&self, command: &str) -> Result<String, String> {
        let (expected, result) = self
            .lock()
            .unwrap()
            .endpoint
            .pop_front()
            .expect("意外请求接收器");
        assert_eq!(command, expected);
        result
    }
}

type Job = Box<dyn FnOnce()>;
type Tick = Rc<dyn Fn()>;

struct MemoryRuntime {
    ui: slint::Weak<AppWindow>,
    io: Arc<Mutex<Transport>>,
    jobs: RefCell<VecDeque<Job>>,
    drop_tick: RefCell<Option<Tick>>,
    receive_tick: RefCell<Option<Tick>>,
    paused: Cell<bool>,
    #[cfg(windows)]
    hidden: Cell<bool>,
    clock: Cell<i64>,
}

impl MemoryRuntime {
    fn new(ui: &AppWindow) -> Self {
        Self {
            ui: ui.as_weak(),
            io: Arc::default(),
            jobs: RefCell::default(),
            drop_tick: RefCell::default(),
            receive_tick: RefCell::default(),
            paused: Cell::default(),
            #[cfg(windows)]
            hidden: Cell::default(),
            clock: Cell::default(),
        }
    }

    fn slot(&self, timer: Slot) -> &RefCell<Option<Tick>> {
        match timer {
            Slot::Drop => &self.drop_tick,
            Slot::Receive => &self.receive_tick,
        }
    }
    fn run(&self) -> bool {
        let job = self.jobs.borrow_mut().pop_front();
        if let Some(job) = job {
            job();
            true
        } else {
            false
        }
    }
    fn fire(&self, timer: Slot) {
        let tick = match timer {
            Slot::Drop => self.drop_tick.take(),
            Slot::Receive => self.receive_tick.borrow().clone(),
        };
        if let Some(tick) = tick {
            tick();
        }
    }
}

impl Runtime for MemoryRuntime {
    type Ui = AppWindow;
    type Io = Arc<Mutex<Transport>>;
    fn ui(&self) -> Option<Self::Ui> {
        self.ui.upgrade()
    }
    fn io(&self) -> Self::Io {
        self.io.clone()
    }
    fn exit_paused(&self) -> bool {
        self.paused.get()
    }
    #[cfg(windows)]
    fn hide(&self, _: &AppWindow) -> bool {
        self.hidden.get()
    }
    fn receipt_time(&self, _: Instant) -> (chrono::DateTime<chrono::FixedOffset>, Duration) {
        let at = self.clock.get() + 1;
        self.clock.set(at);
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T00:00:00+08:00").unwrap();
        (
            now + chrono::TimeDelta::seconds(at),
            Duration::from_millis(5),
        )
    }
    fn stop(&self, timer: Slot) {
        drop(self.slot(timer).take());
    }
    fn start(&self, timer: Slot, _: TimerMode, _: Duration, tick: impl Fn() + 'static) {
        drop(self.slot(timer).replace(Some(Rc::new(tick))));
    }
    fn background<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
        done: impl FnOnce(Result<T, String>) + 'static,
    ) {
        self.jobs
            .borrow_mut()
            .push_back(Box::new(move || done(job())));
    }
}

fn controller(
    root: Result<PathBuf, String>,
) -> (AppWindow, Rc<ClipboardController<MemoryRuntime>>) {
    let ui = crate::gui::model_fixture::model();
    let runtime = MemoryRuntime::new(&ui);
    #[cfg(windows)]
    {
        let mut io = runtime.io.lock().unwrap();
        io.endpoint.push_back((
            "clipboard:status",
            Ok(serde_json::to_string(&ReceiveStatus::default()).unwrap()),
        ));
    }
    let controller = wire_with_runtime(&ui, root, runtime);
    #[cfg(windows)]
    assert!(controller.runtime.run());
    (ui, controller)
}

#[cfg(windows)]
fn receiver(c: &ClipboardController<MemoryRuntime>, status: &str, error: &str, entries: Vec<u64>) {
    c.runtime.io.lock().unwrap().endpoint.push_back((
        "clipboard:status",
        Ok(serde_json::to_string(&ReceiveStatus {
            status: status.into(),
            error: error.into(),
            entries,
        })
        .unwrap()),
    ));
}

fn configure(c: &Rc<ClipboardController<MemoryRuntime>>, ui: &AppWindow, repo: &str) {
    #[cfg(windows)]
    {
        c.runtime
            .io
            .lock()
            .unwrap()
            .attach
            .push_back(Ok("已装配".into()));
        receiver(c, "", "", Vec::new());
    }
    ui.clip().invoke_save_repository(repo.into());
    #[cfg(windows)]
    assert!(c.runtime.run());
}

#[test]
fn send_completion_keeps_new_work_and_logs_original_sent_text() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    configure(&c, &ui, "git@host:repo");
    c.runtime
        .io
        .lock()
        .unwrap()
        .send
        .extend([Ok(()), Err("远端拒收".into()), Ok(())]);
    ui.clip().set_draft("甲乙".into());
    ui.clip().invoke_edited("甲乙".into());
    assert_eq!(ui.clip().get_byte_count(), 6);
    assert!(ui.clip().get_can_send());
    ui.clip().invoke_send();
    assert!(c.sending() && !ui.clip().get_can_send());
    #[cfg(windows)]
    assert!(c.active());
    ui.clip().invoke_replace_selection("新".into(), 3, 6);
    assert!(c.runtime.run());
    assert!(!c.sending());
    assert_eq!(ui.clip().get_draft().as_str(), "甲新");
    assert_eq!(
        ui.clip().get_logs().row_data(0).unwrap().summary.as_str(),
        "甲乙"
    );
    assert_eq!(
        ui.clip().get_logs().row_data(0).unwrap().time.as_str(),
        "00:00:01"
    );
    assert_eq!(
        ui.clip().get_logs().row_data(0).unwrap().elapsed.as_str(),
        "5 ms"
    );
    assert_eq!(
        c.runtime.io.lock().unwrap().sent[0],
        ("git@host:repo".to_owned(), vec![Item::Text("甲乙".into())])
    );

    ui.clip().invoke_send();
    c.runtime.run();
    assert_eq!(ui.clip().get_error().as_str(), "发送失败：远端拒收");
    assert_eq!(ui.clip().get_status().as_str(), "发送失败");
    assert_eq!(ui.clip().get_draft().as_str(), "甲新");
    ui.clip().invoke_send();
    c.runtime.run();
    assert!(ui.clip().get_draft().is_empty() && ui.clip().get_error().is_empty());
    assert_eq!(
        ui.clip().get_logs().row_data(0).unwrap().summary.as_str(),
        "甲新"
    );

    ui.clip().invoke_copy_log(-1);
    assert!(!c.runtime.run());
    c.runtime
        .io
        .lock()
        .unwrap()
        .copy
        .extend([Ok(()), Err("剪贴板忙".into())]);
    ui.clip().invoke_copy_log(0);
    c.runtime.run();
    assert_eq!(ui.clip().get_status().as_str(), "已复制日志正文");
    assert_eq!(c.runtime.io.lock().unwrap().copied, ["甲新"]);
    ui.clip().invoke_copy_log(0);
    c.runtime.run();
    assert_eq!(ui.clip().get_error().as_str(), "剪贴板忙");
}

#[test]
fn paste_serializes_preparation_and_clear_drops_late_results() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    configure(&c, &ui, "git@host:repo");
    let text = "长".repeat(EDIT_LIMIT);
    c.runtime.io.lock().unwrap().paste.extend([
        Ok(Input::Text("过期".into())),
        Err("暂不可读".into()),
        Ok(Input::Text("短".into())),
        Ok(Input::Text(text.clone())),
    ]);
    ui.clip().invoke_paste();
    ui.clip().invoke_paste();
    assert!(ui.clip().get_preparing() && !ui.clip().get_can_send());
    ui.clip().invoke_clear();
    ui.clip().invoke_paste();
    ui.clip().invoke_paste();
    ui.clip().invoke_paste();
    c.runtime.run();
    assert!(ui.clip().get_draft().is_empty());
    assert!(ui.clip().get_preparing());
    c.runtime.run();
    assert_eq!(ui.clip().get_error().as_str(), "暂不可读");
    c.runtime.run();
    assert_eq!(ui.clip().get_draft().as_str(), "短");
    c.runtime.run();
    let part = ui.clip().get_parts().row_data(0).unwrap();
    assert_eq!(part.preview.as_str(), format!("短{}", "长".repeat(59)));
    assert!(!part.editable);
    assert_eq!(ui.clip().get_byte_count(), count(text.len() + "短".len()));
    assert!(ui.clip().get_can_send() && !ui.clip().get_preparing());
    ui.clip().invoke_edit_part(0);
    assert!(ui.clip().get_draft().is_empty());
    ui.clip().invoke_remove_part(0);
    assert!(!ui.clip().get_can_send() && ui.clip().get_parts().row_count() == 0);
    ui.clip().set_draft(text.as_str().into());
    ui.clip().invoke_edited(text.as_str().into());
    assert_eq!(ui.clip().get_parts().row_count(), 1);
    assert!(ui.clip().get_draft().is_empty());
}

#[test]
fn drop_groups_real_file_snapshots_and_does_not_consume_another_pages_drop() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    let first = dir.path().join("首个.txt");
    let second = dir.path().join("第二个.txt");
    std::fs::write(&first, b"a").unwrap();
    std::fs::write(&second, b"bc").unwrap();
    c.drop_file(&first);
    c.runtime.fire(Slot::Drop);
    assert!(!c.runtime.run());
    ui.set_active_page(PageKey::CrossClipboard);
    ui.set_confirm_kind(1);
    c.drop_file(&dir.path().join("弹窗期间.txt"));
    c.runtime.fire(Slot::Drop);
    assert!(!c.runtime.run());
    ui.set_confirm_kind(0);
    c.drop_file(&first);
    c.drop_file(&second);
    assert!(!ui.clip().get_preparing());
    c.runtime.fire(Slot::Drop);
    assert!(ui.clip().get_preparing());
    c.runtime.run();
    assert!(!ui.clip().get_preparing());
    assert_eq!(ui.clip().get_byte_count(), 3);
    assert_eq!(
        ui.clip()
            .get_parts()
            .iter()
            .map(|row| row.preview.to_string())
            .collect::<Vec<_>>(),
        ["首个.txt", "第二个.txt"]
    );
    c.drop_file(&first);
    ui.clip().invoke_clear();
    c.runtime.fire(Slot::Drop);
    assert!(!c.runtime.run());
    assert_eq!(ui.clip().get_parts().row_count(), 0);
}

#[test]
fn changing_configuration_cancels_old_connection_probe_and_pause_is_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    configure(&c, &ui, "git@host:old");
    ui.clip()
        .invoke_save_repository("https://secret@host/repo".into());
    assert_eq!(ui.clip().get_repository().as_str(), "git@host:old");
    ui.clip().invoke_test_connection("".into());
    assert_eq!(ui.clip().get_error().as_str(), "请填写仓库地址");
    ui.clip().invoke_test_connection("git@host:old".into());
    assert!(!ui.clip().get_can_test());
    configure(&c, &ui, "git@host:new");
    c.runtime.run();
    assert_eq!(ui.clip().get_status().as_str(), "等待新内容");
    assert!(ui.clip().get_can_test());
    assert!(ui.clip().get_error().is_empty());

    c.runtime
        .io
        .lock()
        .unwrap()
        .check
        .extend([Err("拒绝访问".into()), Ok(())]);
    ui.clip().invoke_test_connection("git@host:new".into());
    c.runtime.run();
    assert_eq!(ui.clip().get_status().as_str(), "连接失败");
    assert_eq!(ui.clip().get_error().as_str(), "拒绝访问");
    ui.clip().invoke_test_connection("git@host:new".into());
    c.runtime.run();
    assert_eq!(ui.clip().get_status().as_str(), "连接成功");
    assert!(ui.clip().get_error().is_empty());

    #[cfg(windows)]
    {
        c.runtime
            .io
            .lock()
            .unwrap()
            .attach
            .push_back(Ok("已装配".into()));
        receiver(&c, "", "", Vec::new());
    }
    ui.clip().invoke_pause_changed(true);
    #[cfg(windows)]
    assert!(c.runtime.run());
    assert!(ui.clip().get_paused());
    let settings =
        Settings::load(&jchtools_cross_clipboard::settings_path(dir.path()).unwrap()).unwrap();
    assert!(settings.paused);
    c.runtime.paused.set(true);
    ui.clip().invoke_pause_changed(false);
    ui.clip().invoke_paste();
    ui.clip().invoke_send();
    ui.clip().invoke_test_connection("git@host:new".into());
    ui.clip().invoke_copy_log(0);
    assert!(!c.runtime.run());
    assert!(ui.clip().get_paused());
    assert_eq!(ui.clip().get_status().as_str(), "已暂停自动接收");
}

#[test]
fn closing_controller_cancels_pending_send_even_when_worker_already_exists() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    configure(&c, &ui, "git@host:repo");
    c.replace_selection(&ui, "还未发送", 0, 0);
    ui.clip().invoke_send();
    let delayed = c.runtime.jobs.borrow_mut().pop_front().unwrap();
    let io = c.runtime.io();
    drop(c);
    delayed();
    assert!(io.lock().unwrap().sent.is_empty());
    assert!(ui.clip().get_logs().row_count() == 0);
    assert_eq!(ui.clip().get_draft().as_str(), "还未发送");
}

#[test]
fn unavailable_configuration_does_not_publish_unsaved_repository() {
    let (ui, _controller) = controller(Err("无配置目录".into()));
    assert_eq!(ui.clip().get_error().as_str(), "无配置目录");
    ui.clip().invoke_save_repository("git@host:repo".into());
    assert_eq!(ui.clip().get_error().as_str(), "无配置目录");
    assert!(ui.clip().get_repository().is_empty());
}

#[cfg(windows)]
#[test]
fn receiver_retries_restarts_and_never_applies_an_old_generation() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    c.runtime
        .io
        .lock()
        .unwrap()
        .attach
        .push_back(Err("后台启动失败".into()));
    ui.clip().invoke_save_repository("git@host:repo".into());
    c.runtime.run();
    assert_eq!(ui.clip().get_error().as_str(), "后台启动失败");
    c.runtime
        .io
        .lock()
        .unwrap()
        .attach
        .extend([Ok("旧".into()), Ok("新".into())]);
    receiver(&c, "旧接收状态", "旧接收错误", Vec::new());
    c.runtime.fire(Slot::Receive);
    c.runtime.fire(Slot::Receive);
    ui.clip().invoke_save_repository("git@host:new".into());
    c.runtime.run();
    assert_eq!(ui.clip().get_status().as_str(), "等待新内容");
    assert!(ui.clip().get_error().is_empty());
    receiver(&c, "已收到", "远端警告", vec![9]);
    let row = ReceiveLog {
        id: 9,
        at: 99,
        time: "00:11:22".into(),
        result: "接收成功".into(),
        summary: "远端日志".into(),
        size: "7 B".into(),
        elapsed: "1 ms".into(),
        can_copy: true,
    };
    c.runtime
        .io
        .lock()
        .unwrap()
        .endpoint
        .push_back(("clipboard:log:9", Ok(serde_json::to_string(&row).unwrap())));
    c.runtime.run();
    assert_eq!(ui.clip().get_status().as_str(), "已收到");
    assert_eq!(ui.clip().get_error().as_str(), "远端警告");
    assert_eq!(
        ui.clip().get_logs().row_data(0).unwrap().summary.as_str(),
        "远端日志"
    );
    c.runtime.fire(Slot::Receive);
    assert!(!c.runtime.run());
    ui.set_active_page(PageKey::CrossClipboard);
    let history = ui.clip().get_logs();
    receiver(&c, "当前没有新内容", "", vec![9]);
    c.runtime.paused.set(true);
    c.runtime.fire(Slot::Receive);
    assert!(!c.runtime.run());
    assert_eq!(ui.clip().get_status().as_str(), "已收到");
    c.runtime.paused.set(false);
    c.runtime.fire(Slot::Receive);
    c.runtime.run();
    assert_eq!(ui.clip().get_status().as_str(), "当前没有新内容");
    assert!(ui.clip().get_error().is_empty());
    assert!(
        history == ui.clip().get_logs(),
        "无变化的轮询不能让日志列表重建"
    );
    c.runtime
        .io
        .lock()
        .unwrap()
        .endpoint
        .push_back(("clipboard:copy:9", Ok("已复制".into())));
    ui.clip().invoke_copy_log(0);
    c.runtime.run();
    assert_eq!(ui.clip().get_status().as_str(), "已复制日志正文");

    ui.clip().invoke_copy_log(0);
    let delayed = c.runtime.jobs.borrow_mut().pop_front().unwrap();
    configure(&c, &ui, "git@host:after-copy");
    c.runtime
        .io
        .lock()
        .unwrap()
        .endpoint
        .push_back(("clipboard:copy:9", Ok("不能执行".into())));
    delayed();
    assert!(ui.clip().get_logs().row_count() == 0);
    assert_eq!(ui.clip().get_status().as_str(), "等待新内容");
    assert_eq!(
        c.runtime.io.lock().unwrap().endpoint.front().unwrap().0,
        "clipboard:copy:9"
    );
}

#[cfg(windows)]
#[test]
fn exiting_with_queued_remote_log_copy_does_not_touch_the_clipboard() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    c.runtime
        .io
        .lock()
        .unwrap()
        .attach
        .push_back(Ok("已装配".into()));
    receiver(&c, "收到远端日志", "", vec![5]);
    let row = ReceiveLog {
        id: 5,
        at: 10,
        time: "00:00:10".into(),
        result: "接收成功".into(),
        summary: "远端日志".into(),
        size: "20 B".into(),
        elapsed: "1 ms".into(),
        can_copy: true,
    };
    c.runtime
        .io
        .lock()
        .unwrap()
        .endpoint
        .push_back(("clipboard:log:5", Ok(serde_json::to_string(&row).unwrap())));
    ui.clip().invoke_save_repository("git@host:repo".into());
    c.runtime.run();
    assert!(ui.clip().get_logs().row_data(0).unwrap().can_copy);

    c.runtime
        .io
        .lock()
        .unwrap()
        .endpoint
        .push_back(("clipboard:copy:5", Ok("成功".into())));
    ui.clip().invoke_copy_log(0);
    c.stop_for_exit();
    c.runtime.run();

    // 待处理复制不能在收发已取消以后交给后台系统剪贴板。
    assert_eq!(
        c.runtime.io.lock().unwrap().endpoint.front().unwrap().0,
        "clipboard:copy:5"
    );
    assert_eq!(ui.clip().get_status().as_str(), "收到远端日志");
    assert!(ui.clip().get_error().is_empty());
}

#[test]
fn cancelled_local_log_copy_does_not_overwrite_new_status() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    configure(&c, &ui, "git@host:old");
    c.runtime.io.lock().unwrap().send.push_back(Ok(()));
    c.replace_selection(&ui, "可复制的旧正文", 0, 0);
    ui.clip().invoke_send();
    c.runtime.run();

    ui.clip().invoke_copy_log(0);
    configure(&c, &ui, "git@host:new");
    // Windows 先处理上一仓库留下的任务，其他平台没有接收轮询。
    c.runtime.run();

    assert_eq!(ui.clip().get_repository().as_str(), "git@host:new");
    assert_eq!(ui.clip().get_status().as_str(), "等待新内容");
    assert!(ui.clip().get_error().is_empty());
    assert!(c.runtime.io.lock().unwrap().copied.is_empty());
}

#[cfg(windows)]
#[test]
fn exiting_discards_drop_batches_cancels_transport_and_preserves_tray_feedback() {
    let dir = tempfile::tempdir().unwrap();
    let (ui, c) = controller(Ok(dir.path().to_path_buf()));
    configure(&c, &ui, "git@host:repo");
    ui.clip().invoke_to_tray();
    assert!(ui.clip().get_error().contains("普通最小化"));
    c.runtime.hidden.set(true);
    ui.clip().invoke_to_tray();
    ui.set_active_page(PageKey::CrossClipboard);
    c.replace_selection(&ui, "尚未发送", 0, 0);
    ui.clip().invoke_send();
    c.drop_file(&dir.path().join("不存在.txt"));
    assert!(c.active());
    c.stop_for_exit();
    c.runtime.fire(Slot::Drop);
    c.runtime.fire(Slot::Receive);
    c.runtime.run();
    assert!(!c.active());
    assert!(c.runtime.io.lock().unwrap().sent.is_empty());
    assert_eq!(ui.clip().get_draft().as_str(), "尚未发送");
}
