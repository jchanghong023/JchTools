use super::super::engine::activate_runtime_with;
use super::super::engine::tests::{
    fake_engine, fake_engine_with_capabilities, install_fixture, valid_capabilities, FakeProcess,
    FakeWorker,
};
use super::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::atomic::AtomicU64;
use tracing::{span, Event, Metadata, Subscriber};

#[path = "tests_service.rs"]
mod service;

fn retire_idle(host: Option<&Arc<HostedState>>, paused: impl FnOnce() -> bool) -> bool {
    retire_idle_with(host, paused, || true)
}

const ROOT: &str = "saved-runtime";
type TestEngine = Engine<FakeProcess>;

#[derive(Default)]
struct EventFields(BTreeMap<&'static str, String>);

impl tracing::field::Visit for EventFields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name(), value.to_owned());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

struct EventCapture {
    ids: AtomicU64,
    events: Arc<Mutex<Vec<EventFields>>>,
}

impl Subscriber for EventCapture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(self.ids.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = EventFields::default();
        event.record(&mut fields);
        self.events.lock().unwrap().push(fields);
    }
}

fn capture(run: impl FnOnce()) -> Vec<EventFields> {
    let events = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::with_default(
        EventCapture {
            ids: AtomicU64::new(1),
            events: Arc::clone(&events),
        },
        run,
    );
    let collected = std::mem::take(&mut *events.lock().unwrap());
    collected
}

impl EventFields {
    fn is(&self, name: &str) -> bool {
        self.get("event") == Some(name)
    }

    fn get(&self, field: &str) -> Option<&str> {
        self.0.get(field).map(String::as_str)
    }
}

fn event_named<'a>(events: &'a [EventFields], name: &str) -> &'a EventFields {
    events
        .iter()
        .find(|event| event.is(name))
        .unwrap_or_else(|| panic!("缺少诊断事件 {name}"))
}

fn terminal(receiver: mpsc::Receiver<Value>) -> Value {
    receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("应收到引擎终态")
}

fn break_communication(engine: &TestEngine, worker: &FakeWorker) {
    let response = engine
        .submit(json!({"id":"query","command":"capabilities"}))
        .unwrap();
    worker.respond(json!({"id":"unregistered","ok":true}));
    assert_eq!(terminal(response)["error_kind"], "process_exited");
}

#[derive(Default)]
struct MemoryPipe<'a> {
    input: Cursor<Vec<u8>>,
    output: Vec<u8>,
    trusted: bool,
    deadline_calls: Cell<usize>,
    fail_deadline_at: Option<usize>,
    fail_write: bool,
    fail_delivery: bool,
    on_write: Option<&'a dyn Fn()>,
    on_delivery: Option<&'a dyn Fn()>,
    exited: bool,
    disconnected: Option<&'a AtomicBool>,
}

impl MemoryPipe<'_> {
    fn lines(&self) -> Vec<Value> {
        self.output
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }
}

impl Read for MemoryPipe<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.input.read(output)
    }
}

impl Write for MemoryPipe<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.fail_write {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.output.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(on_write) = self.on_write {
            on_write();
        }
        Ok(())
    }
}

impl BrokerPipe for &mut MemoryPipe<'_> {
    type Deadline = ();

    fn deadline(&self) -> Result<(), String> {
        let call = self.deadline_calls.get() + 1;
        self.deadline_calls.set(call);
        if self.fail_deadline_at == Some(call) {
            Err("无法建立 I/O 期限".into())
        } else {
            Ok(())
        }
    }

    fn flush_delivery(&self) -> io::Result<()> {
        if let Some(on_delivery) = self.on_delivery {
            on_delivery();
        }
        if self.fail_delivery {
            Err(io::Error::from_raw_os_error(109))
        } else {
            Ok(())
        }
    }

    fn maintenance_allowed(&self) -> bool {
        self.trusted
    }

    fn client_process(&self) -> Caller {
        if self.exited {
            Caller::Gone
        } else {
            Caller::Unconfirmed
        }
    }

    fn client_gone(&self, caller: &Caller) -> bool {
        matches!(caller, Caller::Gone)
            || self.disconnected.is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

struct MemoryRuntime {
    paused: bool,
    exit_committed: bool,
    saved: Result<PathBuf, String>,
    missing: bool,
    next: RefCell<Option<TestEngine>>,
    activated_root: RefCell<Option<PathBuf>>,
}

impl Default for MemoryRuntime {
    fn default() -> Self {
        Self {
            paused: false,
            exit_committed: false,
            saved: Ok(ROOT.into()),
            missing: false,
            next: RefCell::new(None),
            activated_root: RefCell::new(None),
        }
    }
}

impl Runtime<FakeProcess> for MemoryRuntime {
    fn paused(&self) -> bool {
        self.paused
    }

    fn exit_committed(&self) -> bool {
        self.exit_committed
    }

    fn saved_root(&self) -> Result<PathBuf, String> {
        self.saved.clone()
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if self.missing {
            Err(io::ErrorKind::NotFound.into())
        } else {
            Ok(path.to_owned())
        }
    }

    fn spawn(&self, _: &Path) -> Result<TestEngine, String> {
        self.next.borrow_mut().take().ok_or("进程创建失败".into())
    }

    fn activate(
        &self,
        slot: &mut Option<TestEngine>,
        root: &Path,
        preserve_media: bool,
    ) -> Result<Value, String> {
        activate_runtime_with(
            slot,
            root,
            preserve_media,
            Duration::from_secs(2),
            |root| self.spawn(root),
            |root| {
                self.activated_root.replace(Some(root.to_owned()));
                Ok(())
            },
        )
    }
}

fn poison<T>(mutex: &Mutex<T>) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = mutex.lock().unwrap();
        panic!("离线模拟持锁线程异常");
    }));
}

fn control(
    engine: &Mutex<Option<TestEngine>>,
    stopping: &AtomicBool,
    handlers: usize,
    command: &'static str,
    target: &str,
) -> Value {
    let mut pipe = MemoryPipe {
        trusted: true,
        ..Default::default()
    };
    handle_control_request(
        engine,
        stopping,
        &json!({"id":"ctl","command":command,"target_id":target}),
        &mut &mut pipe,
        command,
        (Some(2), Instant::now()),
        &AtomicUsize::new(handlers),
    )
    .unwrap()
    .unwrap();
    let frames = pipe.lines();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["id"], "ctl");
    assert_eq!(frames[0]["jchtools_broker_protocol"], BROKER_PROTOCOL);
    frames.into_iter().next().unwrap()
}

#[test]
fn update_stop_requires_no_scene_tasks_no_other_response_and_no_existing_stop() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 41);
    let document = engine
        .submit(json!({"id":"doc","command":"extract"}))
        .unwrap();
    let slot = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let state = control(&slot, &stopping, 1, "broker-state", "doc");
    assert_eq!(state["active"], 1);
    assert_eq!(state["original_pending"], true);
    assert_eq!(
        control(&slot, &stopping, 1, "broker-update-stop", "doc")["ok"],
        false
    );
    assert!(!stopping.load(Ordering::Acquire));
    worker.respond(json!({"id":"doc","ok":true}));
    assert_eq!(terminal(document)["ok"], true);

    assert_eq!(
        control(&slot, &stopping, 2, "broker-update-stop", "doc")["ok"],
        false
    );
    assert!(!stopping.load(Ordering::Acquire));
    let state = control(&slot, &stopping, 1, "broker-update-state", "doc");
    assert_eq!(state["original_pending"], false);
    assert_eq!(state["stopping"], false);
    assert_eq!(
        control(&slot, &stopping, 1, "broker-update-stop", "doc")["stopping"],
        true
    );
    assert_eq!(
        control(&slot, &stopping, 1, "broker-update-state", "doc")["ok"],
        false
    );
}

#[test]
fn force_stop_distinguishes_snapshot_cancel_from_unfinished_other_scenes() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 42);
    let _snapshot = engine
        .submit(json!({"id":"snap","command":"ocr_snapshot"}))
        .unwrap();
    let _meta = engine
        .submit(json!({"id":"meta","command":"capabilities"}))
        .unwrap();
    let slot = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    assert_eq!(
        control(&slot, &stopping, 1, "broker-force-stop", "snap")["ok"],
        false
    );
    assert!(!stopping.load(Ordering::Acquire));
    let document = {
        let guard = slot.lock().unwrap();
        let engine = guard.as_ref().unwrap();
        engine
            .submit(json!({"id":"cancel-snap","command":"cancel","target_id":"snap"}))
            .unwrap();
        let document = engine
            .submit(json!({"id":"doc","command":"extract"}))
            .unwrap();
        engine
            .submit(json!({"id":"cancel-doc","command":"cancel","target_id":"doc"}))
            .unwrap();
        document
    };
    assert_eq!(
        control(&slot, &stopping, 1, "broker-force-stop", "snap")["ok"],
        false
    );
    assert!(!stopping.load(Ordering::Acquire));
    assert!(worker.operations().is_empty());
    worker.respond(json!({"id":"doc","ok":true}));
    assert_eq!(terminal(document)["ok"], true);
    assert_eq!(
        control(&slot, &stopping, 1, "broker-force-stop", "snap")["stopping"],
        true
    );
    assert!(slot.lock().unwrap().is_none());
    assert_eq!(worker.operations(), ["probe", "kill", "wait"]);
}

#[test]
fn unknown_pending_state_blocks_dangerous_stops_and_preserves_target_visibility() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 43);
    poison(&engine.pending);
    let slot = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    assert_eq!(
        control(&slot, &stopping, 1, "broker-state", "unknown")["original_pending"],
        true
    );
    for command in ["broker-update-stop", "broker-force-stop"] {
        assert_eq!(
            control(&slot, &stopping, 1, command, "unknown")["ok"],
            false
        );
    }
    assert!(!stopping.load(Ordering::Acquire));
    assert!(worker.operations().is_empty());
}

#[test]
fn control_io_failure_preserves_rejection_stage_and_never_stops_on_denial() {
    let (engine, _worker) = fake_engine(Path::new(ROOT), 44);
    engine
        .submit(json!({"id":"doc","command":"extract"}))
        .unwrap();
    let slot = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let mut pipe = MemoryPipe {
        fail_write: true,
        ..Default::default()
    };
    for (command, stage, trusted) in [
        ("broker-update-stop", "response_write", false),
        ("broker-update-stop", "response_write", true),
        ("broker-force-stop", "dispatch", true),
        ("broker-state", "response_write", false),
    ] {
        pipe.trusted = trusted;
        let error = handle_control_request(
            &slot,
            &stopping,
            &json!({"id":"ctl","command":command}),
            &mut &mut pipe,
            command,
            (None, Instant::now()),
            &AtomicUsize::new(1),
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(error.stage, stage);
        assert!(error.error.contains("写入失败"));
        assert!(!stopping.load(Ordering::Acquire));
    }
}

#[test]
fn force_stop_reports_failure_and_keeps_ownership_until_engine_exit() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 45);
    worker.fail_probe();
    let slot = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let error = handle_control_request(
        &slot,
        &stopping,
        &json!({"id":"ctl","command":"broker-force-stop"}),
        &mut &mut MemoryPipe::default(),
        "broker_force_stop",
        (None, Instant::now()),
        &AtomicUsize::new(1),
    )
    .unwrap()
    .unwrap_err();
    assert_eq!(error.stage, "dispatch");
    assert!(error.error.contains("查询旧引擎退出失败"));
    assert!(stopping.load(Ordering::Acquire));
    assert_eq!(slot.lock().unwrap().as_ref().unwrap().child.id(), 45);
}

#[test]
fn restart_only_uses_saved_readable_root_and_does_not_keep_a_failed_spawn() {
    let root = Path::new(ROOT);
    let request = json!({"id":"doc","command":"extract"});
    let mut slot = None;
    for (runtime, expected) in [
        (
            MemoryRuntime {
                saved: Err("未设置引擎".into()),
                ..Default::default()
            },
            "未设置引擎",
        ),
        (
            MemoryRuntime {
                missing: true,
                ..Default::default()
            },
            "目录不可读",
        ),
        (
            MemoryRuntime {
                saved: Ok("different".into()),
                ..Default::default()
            },
            "不一致",
        ),
        (MemoryRuntime::default(), "进程创建失败"),
    ] {
        let error = acquire_engine_for_request(&mut slot, root, &request, &runtime).unwrap_err();
        assert!(error.error.contains(expected), "{error:?}");
        assert!(slot.is_none());
    }
    let (replacement, _worker) = fake_engine(root, 46);
    let runtime = MemoryRuntime {
        next: RefCell::new(Some(replacement)),
        ..Default::default()
    };
    assert!(
        acquire_engine_for_request(&mut slot, root, &request, &runtime)
            .unwrap()
            .is_none()
    );
    assert_eq!(slot.unwrap().child.id(), 46);
}

#[test]
fn stale_runtime_switch_never_kills_active_engine_and_idle_switch_uses_saved_root() {
    let old_root = Path::new("old-runtime");
    let root = Path::new(ROOT);
    let request = json!({"id":"doc","command":"extract"});
    let (engine, worker) = fake_engine(old_root, 47);
    let playback = engine
        .submit(json!({"id":"playing","command":"transcribe"}))
        .unwrap();
    let mut slot = Some(engine);
    let stale = MemoryRuntime {
        saved: Ok("current-config".into()),
        ..Default::default()
    };
    for (runtime, expected) in [
        (
            MemoryRuntime {
                saved: Err("配置不可用".into()),
                ..Default::default()
            },
            "配置不可用",
        ),
        (
            MemoryRuntime {
                missing: true,
                ..Default::default()
            },
            &io::Error::from(io::ErrorKind::NotFound).to_string(),
        ),
        (stale, "请求使用旧目录"),
        (MemoryRuntime::default(), "等待当前任务"),
    ] {
        let error = acquire_engine_for_request(&mut slot, root, &request, &runtime).unwrap_err();
        assert_eq!(error.stage, "runtime_switch_validate");
        assert!(error.error.contains(expected));
        assert_eq!(slot.as_ref().unwrap().root, old_root);
    }
    assert!(worker.operations().iter().all(|op| *op == "probe"));
    worker.respond(json!({"id":"playing","ok":true}));
    assert_eq!(terminal(playback)["ok"], true);
    let (replacement, _worker) = fake_engine(root, 48);
    let runtime = MemoryRuntime {
        next: RefCell::new(Some(replacement)),
        ..Default::default()
    };
    assert!(
        acquire_engine_for_request(&mut slot, root, &request, &runtime)
            .unwrap()
            .is_none()
    );
    assert!(worker.operations().ends_with(&["kill", "wait"]));
    assert_eq!(slot.unwrap().child.id(), 48);
}

#[test]
fn runtime_switch_keeps_old_engine_when_pending_probe_or_termination_fails() {
    for failure in ["pending", "probe", "kill", "wait"] {
        let (engine, worker) = fake_engine(Path::new("old-runtime"), 49);
        match failure {
            "pending" => poison(&engine.pending),
            "probe" => worker.fail_probe(),
            "kill" => worker.fail_kill(),
            "wait" => worker.fail_wait(),
            _ => unreachable!(),
        }
        let mut slot = Some(engine);
        let result = acquire_engine_for_request(
            &mut slot,
            Path::new(ROOT),
            &json!({"id":"q","command":"keepalive"}),
            &MemoryRuntime::default(),
        )
        .unwrap_err();
        assert_eq!(
            result.stage,
            if failure == "probe" {
                "engine_exit_probe"
            } else {
                "runtime_switch_validate"
            }
        );
        assert_eq!(slot.unwrap().child.id(), 49);
    }
}

#[test]
fn canceled_request_does_not_restart_exited_engine_but_broken_engine_is_rebuilt() {
    let root = Path::new(ROOT);
    let (exited, exited_worker) = fake_engine(root, 50);
    exited_worker.exit(3);
    let mut slot = Some(exited);
    let runtime = MemoryRuntime {
        saved: Err("不应读取配置".into()),
        ..Default::default()
    };
    let canceled = acquire_engine_for_request(
        &mut slot,
        root,
        &json!({"id":"cancel","command":"cancel"}),
        &runtime,
    )
    .unwrap()
    .unwrap();
    assert_eq!(canceled, json!({"id":"cancel","ok":true,"accepted":false}));
    assert!(slot.is_none());
    assert_eq!(exited_worker.operations(), ["probe"]);

    let (broken, worker) = fake_engine(root, 51);
    break_communication(&broken, &worker);
    let (replacement, _worker) = fake_engine(root, 52);
    let runtime = MemoryRuntime {
        next: RefCell::new(Some(replacement)),
        ..Default::default()
    };
    slot = Some(broken);
    let events = capture(|| {
        assert!(acquire_engine_for_request(
            &mut slot,
            root,
            &json!({"id":"next","command":"keepalive"}),
            &runtime
        )
        .unwrap()
        .is_none());
    });
    let rebuild = event_named(&events, "xberg_engine_rebuild_started");
    assert_eq!(rebuild.get("old_pid"), Some("51"));
    assert_eq!(rebuild.get("reason"), Some("communication_broken"));
    assert_eq!(worker.operations(), ["probe", "kill", "probe"]);
    assert_eq!(slot.unwrap().child.id(), 52);
}

fn exchange(
    pipe: &mut MemoryPipe<'_>,
    envelope: Value,
    engine: &Mutex<Option<TestEngine>>,
    stopping: &AtomicBool,
    handlers: &Arc<AtomicUsize>,
    runtime: &MemoryRuntime,
) -> Result<(), String> {
    pipe.input = Cursor::new(Vec::new());
    write_json(&mut pipe.input, &envelope).unwrap();
    pipe.input.set_position(0);
    handle_connection(
        pipe,
        engine,
        stopping,
        handlers,
        |engine, stopping, pipe, envelope, request, root, started| {
            dispatch(
                engine, stopping, pipe, envelope, request, root, started, runtime,
            )
        },
    )
}

#[test]
fn acknowledged_inference_releases_engine_lock_but_holds_exit_gate_through_delivery() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 53);
    let engine = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let handlers = Arc::new(AtomicUsize::new(0));
    let on_write = || {
        assert!(engine.try_lock().is_ok(), "客户端未读响应不应持有引擎锁");
    };
    let on_delivery = || {
        assert_eq!(
            control(
                &engine,
                &stopping,
                handlers.load(Ordering::Acquire) + 1,
                "broker-update-stop",
                "doc"
            )["ok"],
            false
        );
    };
    let mut pipe = MemoryPipe {
        on_write: Some(&on_write),
        on_delivery: Some(&on_delivery),
        fail_delivery: true,
        ..Default::default()
    };
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let request = worker.recv_request();
            worker.respond(json!({"id":request["id"],"ok":true,"text":"终态正文"}));
        });
        exchange(
            &mut pipe, json!({"runtime_dir":ROOT,"acknowledge_submission":true,
                "diagnostic":{"operation_id":"operation-1","parent_operation_id":"parent-1","caller_pid":12},
                "request":{"id":"doc","command":"extract","timeout_ms":0}}),
            &engine, &stopping, &handlers, &MemoryRuntime::default(),
        ).unwrap();
    });
    let frames = pipe.lines();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["id"], "doc");
    assert_eq!(frames[0]["jchtools_request_submitted"], true);
    assert_eq!(frames[0]["jchtools_xberg_pid"], 53);
    assert!(frames[0].get("text").is_none());
    assert_eq!(frames[1]["text"], "终态正文");
    assert_eq!(frames[1]["jchtools_xberg_pid"], 53);
    assert_eq!(frames[1]["jchtools_broker_protocol"], BROKER_PROTOCOL);
    assert_eq!(
        control(
            &engine,
            &stopping,
            handlers.load(Ordering::Acquire) + 1,
            "broker-update-stop",
            "doc"
        )["ok"],
        true
    );
}

#[test]
fn acknowledgement_io_errors_cancel_document_and_wait_for_its_original_terminal() {
    for deadline in [true, false] {
        let (engine, worker) = fake_engine(Path::new(ROOT), 54);
        let engine = Mutex::new(Some(engine));
        let stopping = AtomicBool::new(false);
        let mut pipe = MemoryPipe {
            fail_deadline_at: deadline.then_some(1),
            fail_write: !deadline,
            ..Default::default()
        };
        let error = std::thread::scope(|scope| {
            let (engine_ref, stopping_ref) = (&engine, &stopping);
            scope.spawn(move || {
                let original = worker.recv_request();
                assert_eq!(original["id"], "doc");
                let cancel = worker.recv_request();
                assert_eq!(cancel["target_id"], "doc");
                let state = control(engine_ref, stopping_ref, 1, "broker-state", "doc");
                assert_eq!(state["original_pending"], true);
                assert_eq!(state["active"], 1);
                worker.respond(json!({"id":cancel["id"],"ok":true,"accepted":true}));
                worker.respond(json!({"id":original["id"],"ok":false,"error_kind":"cancelled"}));
            });
            dispatch(
                &engine,
                &stopping,
                &mut &mut pipe,
                &json!({"acknowledge_submission":true}),
                json!({"id":"doc","command":"extract"}),
                Path::new(ROOT),
                Instant::now(),
                &MemoryRuntime::default(),
            ).unwrap_err()
        });
        assert_eq!(error.stage, "client_gone");
        assert!(pipe.lines().is_empty());
        assert_eq!(control(&engine, &stopping, 1, "broker-state", "doc")["original_pending"], false);
    }
}

// 断言失败时也关闭替身输出，避免等待原终态的线程阻塞作用域退出。
struct EndWorker<'a>(&'a FakeWorker);

impl Drop for EndWorker<'_> {
    fn drop(&mut self) {
        self.0.exit(0);
    }
}

#[test]
fn lost_snapshot_ack_reserves_the_lane_until_cancelled_terminal() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 54);
    let engine = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let handlers = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        let _end_worker = EndWorker(&worker);
        let task = scope.spawn(|| {
            let mut pipe = MemoryPipe {
                fail_write: true,
                ..Default::default()
            };
            exchange(
                &mut pipe,
                json!({"runtime_dir":ROOT,"acknowledge_submission":true,
                    "request":{"id":"shot","command":"ocr_snapshot","image_base64":"YWJj"}}),
                &engine,
                &stopping,
                &handlers,
                &MemoryRuntime::default(),
            )
        });
        assert_eq!(worker.recv_request()["image_base64"], "YWJj");
        let cancel = worker.recv_request();
        assert_eq!(cancel["command"], "cancel");
        assert_eq!(cancel["target_id"], "shot");
        worker.respond(json!({"id":cancel["id"],"ok":true,"accepted":true}));
        assert_eq!(handlers.load(Ordering::Acquire), 1);
        assert_eq!(
            control(&engine, &stopping, 1, "broker-state", "shot")["original_pending"],
            true
        );
        worker.respond(json!({"id":"shot","ok":false,"error_kind":"cancelled"}));
        assert!(task.join().unwrap().unwrap_err().contains("客户端已离开"));
    });
    assert_eq!(handlers.load(Ordering::Acquire), 0);
    assert_eq!(
        control(&engine, &stopping, 1, "broker-state", "shot")["original_pending"],
        false
    );
}

#[test]
fn closed_conversion_connection_cancels_its_file_and_keeps_the_scene_reserved() {
    for command in ["extract", "transcribe"] {
        let (engine, worker) = fake_engine(Path::new(ROOT), 75);
        let screenshot = engine.submit(json!({"id":"snap","command":"ocr_snapshot"})).unwrap();
        assert_eq!(worker.recv_request()["id"], "snap");
        let engine = Mutex::new(Some(engine));
        let stopping = AtomicBool::new(false);
        let handlers = Arc::new(AtomicUsize::new(0));
        let disconnected = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let _end_worker = EndWorker(&worker);
            let old = scope.spawn(|| {
                let mut pipe = MemoryPipe {
                    disconnected: Some(&disconnected),
                    ..Default::default()
                };
                exchange(
                    &mut pipe,
                    json!({"runtime_dir":ROOT,"acknowledge_submission":true,
                        "request":{"id":"original","command":command}}),
                    &engine,
                    &stopping,
                    &handlers,
                    &MemoryRuntime::default(),
                )
            });
            assert_eq!(worker.recv_request()["id"], "original");
            disconnected.store(true, Ordering::Release);
            let cancel = worker.recv_request();
            assert_eq!(cancel["command"], "cancel");
            assert_eq!(cancel["target_id"], "original");
            worker.respond(json!({"id":cancel["id"],"ok":true,"accepted":true}));
            assert_eq!(control(&engine, &stopping, 1, "broker-state", "original")["original_pending"], true);
            let mut contender = MemoryPipe::default();
            exchange(
                &mut contender,
                json!({"runtime_dir":ROOT,"acknowledge_submission":true,
                    "request":{"id":"next","command":"extract"}}),
                &engine,
                &stopping,
                &handlers,
                &MemoryRuntime::default(),
            ).unwrap();
            assert_eq!(contender.lines()[0]["error_kind"], "scene_busy");
            worker.respond(json!({"id":"snap","ok":true,"text":"独立截图"}));
            assert_eq!(terminal(screenshot)["text"], "独立截图");
            worker.respond(json!({"id":"original","ok":false,"error_kind":"cancelled"}));
            assert!(old.join().unwrap().unwrap_err().contains("客户端已离开"));
            assert_eq!(control(&engine, &stopping, 1, "broker-state", "original")["original_pending"], false);
        });
    }
}

#[test]
fn cli_disconnect_and_lost_ack_cancel_only_the_original_until_its_terminal() {
    for lose_ack in [false, true] {
        let (engine, worker) = fake_engine(Path::new(ROOT), 75);
        let conversion = engine.submit(json!({"id":"doc","command":"extract"})).unwrap();
        let screenshot = engine.submit(json!({"id":"snap","command":"ocr_snapshot"})).unwrap();
        assert_eq!(worker.recv_request()["id"], "doc");
        assert_eq!(worker.recv_request()["id"], "snap");
        let engine = Mutex::new(Some(engine));
        let stopping = AtomicBool::new(false);
        let handlers = Arc::new(AtomicUsize::new(0));
        let disconnected = AtomicBool::new(false);
        let call = |pipe: &mut MemoryPipe<'_>| {
            exchange(
                pipe,
                json!({"runtime_dir":ROOT,"acknowledge_submission":true,
                       "cancel_on_disconnect":true,"request":{"id":"same","command":"ocr_snapshot"}}),
                &engine,
                &stopping,
                &handlers,
                &MemoryRuntime::default(),
            )
        };
        std::thread::scope(|scope| {
            let _end_worker = EndWorker(&worker);
            let original = scope.spawn(|| {
                let mut pipe = MemoryPipe {
                    disconnected: Some(&disconnected),
                    fail_deadline_at: lose_ack.then_some(2),
                    ..Default::default()
                };
                let result = call(&mut pipe);
                (result, pipe.lines())
            });
            let first = worker.recv_request();
            assert_eq!(first["command"], "ocr_snapshot");
            let surviving = scope.spawn(|| {
                let mut pipe = MemoryPipe::default();
                let result = call(&mut pipe);
                (result, pipe.lines())
            });
            if !lose_ack {
                disconnected.store(true, Ordering::Release);
            }
            // The second client and the cancellation can arrive in either order.
            let one = worker.recv_request();
            let two = worker.recv_request();
            let (cancel, second) = if one["command"] == "cancel" { (one, two) } else { (two, one) };
            assert_eq!(second["command"], "ocr_snapshot");
            assert_ne!(first["id"], second["id"]);
            assert_eq!(cancel["command"], "cancel");
            assert_eq!(cancel["target_id"], first["id"]);

            worker.respond(json!({"id":cancel["id"],"ok":true,"accepted":true}));
            worker.respond(json!({"id":"doc","ok":true,"text":"conversion"}));
            worker.respond(json!({"id":"snap","ok":true,"text":"screenshot"}));
            worker.respond(json!({"id":second["id"],"ok":true,"text":"surviving CLI"}));
            assert_eq!(terminal(conversion)["text"], "conversion");
            assert_eq!(terminal(screenshot)["text"], "screenshot");
            let (response, frames) = surviving.join().unwrap();
            response.unwrap();
            assert_eq!(frames[1]["id"], "same");
            assert_eq!(frames[1]["text"], "surviving CLI");

            let id = first["id"].as_str().unwrap();
            let state = control(&engine, &stopping, 1, "broker-state", id);
            assert_eq!(state["original_pending"], true);
            assert_eq!(state["active"], 1);
            assert!(!original.is_finished());
            assert_eq!(control(&engine, &stopping, 1, "broker-update-stop", id)["ok"], false);
            worker.respond(json!({"id":id,"ok":true,"text":"discarded late result"}));
            let (response, frames) = original.join().unwrap();
            assert!(response.unwrap_err().contains("客户端已离开"));
            assert_eq!(frames.len(), if lose_ack { 0 } else { 1 });
            assert_eq!(control(&engine, &stopping, 1, "broker-update-stop", id)["ok"], true);
            assert!(!worker.operations().contains(&"kill"));
        });
    }
}

#[test]
fn native_dispatch_checks_all_bundled_assets_before_touching_the_engine_slot() {
    let root = tempfile::tempdir().unwrap();
    let slot = Mutex::new(None);
    let command = json!({"id":"activate","command":"broker-activate-bundled"});
    let mut pipe = MemoryPipe::default();
    let error = dispatch_inference(
        &slot,
        &AtomicBool::new(false),
        &mut &mut pipe,
        &json!({}),
        command,
        root.path(),
        Instant::now(),
    ).unwrap_err();
    assert_eq!(error.stage, "bundled_activation");
    assert!(error.error.contains("Xberg 资产") && error.error.contains("缺失"), "{error:?}");
    assert!(slot.lock().unwrap().is_none(), "随包目录不完整时不得创建共享进程");
}

#[test]
fn disconnect_requires_a_confirmed_exit_or_pipe_close() {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER};

    let no_pid = Caller::<u32>::observe(None, |_| panic!("没有 PID 不应打开进程"));
    assert!(!no_pid.disconnected(|_| panic!("没有进程"), || Ok(())));

    let absent = Caller::<u32>::observe(Some(11), |_| Err(io::Error::from_raw_os_error(i32::try_from(ERROR_INVALID_PARAMETER).unwrap())));
    assert!(absent.disconnected(|_| panic!("进程已经退出"), || panic!("已确认退出不必再查管道")));

    let denied = i32::try_from(ERROR_ACCESS_DENIED).unwrap();
    let inaccessible = Caller::<u32>::observe(Some(11), |_| Err(io::Error::from_raw_os_error(denied)));
    assert!(!inaccessible.disconnected(|_| panic!("没有已确认进程"), || Err(io::Error::from_raw_os_error(denied))));
    for close in [ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, ERROR_NO_DATA] {
        assert!(inaccessible.disconnected(|_| panic!("没有已确认进程"), || Err(io::Error::from_raw_os_error(i32::try_from(close).unwrap()))));
    }

    let observed = Caller::observe(Some(11), |pid| Ok(pid * 2));
    assert!(!observed.disconnected(|process| *process != 22, || Ok(())));
    assert!(observed.disconnected(|process| *process == 22, || panic!("不能在原进程退出后查询其他 PID")));
}

#[test]
fn regular_file_cannot_pass_broker_pipe_or_peer_validation() {
    let file = tempfile::tempfile().unwrap();
    assert!(super::super::client::pipe_server_pid(&file).is_none());
    assert!(!file.maintenance_allowed());
    let caller = file.client_process();
    assert!(matches!(caller, Caller::Unconfirmed));
    assert!(!file.client_gone(&caller), "错误句柄不是已经证实的管道断连");
    assert!(connect_pipe_instance(&file).is_err());
}

#[test]
fn queued_cli_terminal_is_discarded_if_caller_is_already_gone() {
    let (end, terminal) = mpsc::channel();
    end.send(json!({"id":"original","ok":true,"text":"late body"})).unwrap();
    let error = wait_owned_terminal(
        &terminal, || true, || panic!("真实终态已到，不得补发取消"),
        false, Duration::from_secs(1), true,
    ).unwrap_err();
    assert_eq!(error.stage, "client_gone");
    assert!(!error.error.contains("late body"));
}

#[test]
fn cli_timeout_retries_targeted_cancellation_and_discards_the_late_terminal() {
    let (end, terminal) = mpsc::channel();
    let mut attempts = 0;
    let error = wait_owned_terminal(
        &terminal,
        || false,
        || {
            attempts += 1;
            if attempts == 1 {
                return false;
            }
            end.send(json!({"id":"timed-out","ok":true,"text":"late result"})).unwrap();
            true
        },
        false,
        Duration::ZERO,
        true,
    ).unwrap_err();
    assert_eq!(attempts, 2, "一次排队不成功不能遗失请求取消");
    assert_eq!(error.stage, "client_gone");
    assert!(!error.error.contains("late result"));
}

#[test]
fn missing_cli_terminal_distinguishes_abandonment_from_engine_failure() {
    let (end, terminal) = mpsc::channel();
    drop(end);
    for (abandoned, stage) in [(false, "engine_terminal_wait"), (true, "client_gone")] {
        let error = wait_owned_terminal(
            &terminal,
            || panic!("无引擎终态通道时无需查客户端"),
            || panic!("无引擎终态通道时不得取消未来任务"),
            abandoned,
            Duration::from_secs(1),
            true,
        ).unwrap_err();
        assert_eq!(error.stage, stage);
    }
}

#[test]
fn caller_already_gone_does_not_start_or_submit_inference() {
    let (replacement, _worker) = fake_engine(Path::new(ROOT), 79);
    let runtime = MemoryRuntime { next: RefCell::new(Some(replacement)), ..Default::default() };
    let slot = Mutex::new(None);
    let error = dispatch(
        &slot,
        &AtomicBool::new(false),
        &mut &mut MemoryPipe { exited: true, ..Default::default() },
        &json!({"cancel_on_disconnect":true}),
        json!({"id":"preflight","command":"ocr_snapshot"}),
        Path::new(ROOT),
        Instant::now(),
        &runtime,
    ).unwrap_err();
    assert_eq!(error.stage, "client_gone");
    assert!(runtime.next.borrow().is_some());
    assert!(slot.lock().unwrap().is_none());
}

#[test]
fn expired_ownership_never_cancels_reused_ids_in_replacement_generation() {
    let root = Path::new(ROOT);
    let (previous, old_worker) = fake_engine(root, 76);
    let original = previous.submit_cli(json!({"id":"reused","command":"ocr_snapshot"})).unwrap();
    let generation = Arc::clone(&previous.pending);
    assert_eq!(old_worker.recv_request()["id"], "reused");
    old_worker.respond(json!({"id":"reused","ok":true}));
    assert_eq!(terminal(original)["ok"], true);

    let slot = Mutex::new(Some(previous));
    assert!(cancel_original(&slot, &generation, "reused", "cli"));
    let check = slot.lock().unwrap().as_ref().unwrap().submit(json!({"id":"marker","command":"capabilities"})).unwrap();
    assert_eq!(old_worker.recv_request()["id"], "marker");
    old_worker.respond(json!({"id":"marker","ok":true}));
    assert_eq!(terminal(check)["ok"], true);

    stop_owned_engine(&mut slot.lock().unwrap(), "test_recovery").unwrap();
    let (replacement, worker) = fake_engine(root, 76); // PID alone is not a generation.
    let new = replacement.submit_cli(json!({"id":"reused","command":"ocr_snapshot"})).unwrap();
    *slot.lock().unwrap() = Some(replacement);
    assert!(cancel_original(&slot, &generation, "reused", "cli"));
    let check = slot.lock().unwrap().as_ref().unwrap().submit(json!({"id":"marker","command":"capabilities"})).unwrap();
    assert_eq!(worker.recv_request()["id"], "reused");
    assert_eq!(worker.recv_request()["id"], "marker");
    worker.respond(json!({"id":"marker","ok":true}));
    worker.respond(json!({"id":"reused","ok":true,"text":"new generation"}));
    assert_eq!(terminal(check)["ok"], true);
    assert_eq!(terminal(new)["text"], "new generation");
}

#[test]
fn confirmed_exit_fails_all_original_requests_even_if_stdout_has_not_closed() {
    let root = Path::new(ROOT);
    let (engine, worker) = fake_engine(root, 80);
    let old = engine.submit_cli(json!({"id":"original","command":"ocr_snapshot"})).unwrap();
    assert_eq!(worker.recv_request()["id"], "original");
    worker.mark_exited_before_eof();
    let (replacement, new_worker) = fake_engine(root, 81);
    let runtime = MemoryRuntime { next: RefCell::new(Some(replacement)), ..Default::default() };
    let mut slot = Some(engine);
    assert!(acquire_engine_for_request(
        &mut slot, root, &json!({"id":"next","command":"keepalive"}), &runtime,
    ).unwrap().is_none());
    assert_eq!(terminal(old)["error_kind"], "process_exited");
    assert_eq!(worker.operations(), ["probe"], "已知退出不需要再终结");
    let replacement = slot.unwrap();
    let new = replacement.submit_cli(json!({"id":"next","command":"ocr_snapshot"})).unwrap();
    assert_eq!(new_worker.recv_request()["id"], "next");
    new_worker.respond(json!({"id":"next","ok":true,"text":"new generation"}));
    assert_eq!(terminal(new)["text"], "new generation");
}

#[test]
fn broken_engine_blocks_maintenance_and_replacement_until_original_exit_is_confirmed() {
    let root = Path::new(ROOT);
    let (engine, worker) = fake_engine(root, 77);
    break_communication(&engine, &worker);
    worker.fail_kill();
    let slot = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let next_request = json!({"id":"next","command":"ocr_snapshot"});
    let (next, _new_worker) = fake_engine(root, 78);
    let runtime = MemoryRuntime { next: RefCell::new(Some(next)), ..Default::default() };
    let mut watchdog = Watchdog::default();
    assert!(!watchdog.poll(&slot, false, &AtomicUsize::new(0), Instant::now(), || true));
    let state = control(&slot, &stopping, 1, "broker-state", "original");
    assert!(state["active"].is_null());
    assert_eq!(state["original_pending"], true);
    assert_eq!(control(&slot, &stopping, 1, "broker-update-stop", "original")["ok"], false);
    {
        let mut slot = slot.lock().unwrap();
        assert_eq!(acquire_engine_for_request(&mut slot, root, &next_request, &runtime).unwrap_err().stage, "engine_reap");
        assert_eq!(slot.as_ref().unwrap().child.id(), 77);
    }
    assert!(runtime.next.borrow().is_some());

    worker.exit(1);
    let mut slot = slot.lock().unwrap();
    assert!(acquire_engine_for_request(&mut slot, root, &next_request, &runtime).unwrap().is_none());
    assert_eq!(slot.as_ref().unwrap().child.id(), 78);
}

#[test]
fn exit_confirmation_preserves_inference_for_running_tasks() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 55);
    let engine = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let handlers = Arc::new(AtomicUsize::new(0));
    let runtime = MemoryRuntime { paused: true, ..Default::default() };
    let mut pipe = MemoryPipe::default();
    exchange(&mut pipe, json!({"runtime_dir":ROOT,"request":{"id":"live","command":"keepalive"}}),
        &engine, &stopping, &handlers, &runtime).unwrap();
    assert_eq!(pipe.lines()[0]["jchtools_xberg_pid"], 55);
    std::thread::scope(|scope| {
        let commands = ["ocr_snapshot", "extract", "transcribe"];
        scope.spawn(move || {
            for command in commands {
                let request = worker.recv_request();
                assert_eq!(request["command"], command);
                worker.respond(json!({"id":request["id"],"ok":true,"text":"已完成"}));
            }
        });
        for command in commands {
            let mut pipe = MemoryPipe::default();
            exchange(&mut pipe, json!({"runtime_dir":ROOT,"acknowledge_submission":true,
                "request":{"id":command,"command":command}}),
                &engine, &stopping, &handlers, &runtime).unwrap();
            assert_eq!(pipe.lines()[1]["text"], "已完成");
        }
    });
}

#[test]
fn keepalive_has_pid_without_submission_and_committed_exit_allows_cancellation() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 55);
    let engine = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let handlers = Arc::new(AtomicUsize::new(0));
    let runtime = MemoryRuntime::default();
    let mut pipe = MemoryPipe::default();
    exchange(&mut pipe, json!({"runtime_dir":ROOT,"acknowledge_submission":true,"request":{"id":"live","command":"keepalive"}}), &engine, &stopping, &handlers, &runtime).unwrap();
    let frames = pipe.lines();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["jchtools_xberg_pid"], 55);
    assert_eq!(frames[0]["ok"], true);
    let runtime = MemoryRuntime {
        paused: true,
        exit_committed: true,
        ..Default::default()
    };
    assert_eq!(
        dispatch(
            &engine,
            &stopping,
            &mut &mut pipe,
            &Value::Null,
            json!({"id":"blocked","command":"extract"}),
            Path::new(ROOT),
            Instant::now(),
            &runtime,
        )
        .unwrap_err()
        .stage,
        "stopping_gate"
    );
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let request = worker.recv_request();
            assert_eq!(request["target_id"], "gone");
            worker.respond(json!({"id":request["id"],"ok":true,"accepted":false}));
        });
        let response = dispatch(
            &engine,
            &stopping,
            &mut &mut pipe,
            &Value::Null,
            json!({"id":"cancel","command":"cancel","target_id":"gone"}),
            Path::new(ROOT),
            Instant::now(),
            &runtime,
        )
        .unwrap();
        assert_eq!(response["accepted"], false);
    });
}

#[test]
fn dispatch_errors_are_protocol_failures_and_activated_response_is_correlated() {
    let (engine, _worker) = fake_engine(Path::new(ROOT), 56);
    let engine = Mutex::new(Some(engine));
    let stopping = AtomicBool::new(false);
    let handlers = Arc::new(AtomicUsize::new(0));
    let mut pipe = MemoryPipe::default();
    let runtime = MemoryRuntime::default();
    exchange(
        &mut pipe,
        json!({"runtime_dir":ROOT,"request":{"command":"extract"}}),
        &engine,
        &stopping,
        &handlers,
        &runtime,
    )
    .unwrap();
    let failure = &pipe.lines()[0];
    assert_eq!(failure["error_kind"], "shared_runtime");
    assert_eq!(failure["error"], "请求 ID 无效");
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let activation = json!({"runtime_dir":root,"request":{"id":"activate","command":"broker-activate-bundled","preserve_media":true}});
    exchange(
        &mut pipe,
        activation.clone(),
        &engine,
        &stopping,
        &handlers,
        &runtime,
    )
    .unwrap();
    let frames = pipe.lines();
    assert_eq!(frames[1]["error_kind"], "shared_runtime");
    assert!(frames[1]["error"].as_str().unwrap().contains("资产"));
    assert_eq!(engine.lock().unwrap().as_ref().unwrap().child.id(), 56);
    assert!(runtime.activated_root.borrow().is_none());

    install_fixture(root, true);
    let (replacement, _replacement_worker) =
        fake_engine_with_capabilities(root, 66, valid_capabilities());
    runtime.next.replace(Some(replacement));
    exchange(
        &mut pipe, activation, &engine, &stopping, &handlers, &runtime,
    )
    .unwrap();
    let frames = pipe.lines();
    assert_eq!(frames[2]["id"], "activate");
    assert_eq!(frames[2]["ok"], true);
    assert_eq!(frames[2]["jchtools_xberg_pid"], 66);
    assert_eq!(frames[2]["jchtools_broker_pid"], std::process::id());
    assert_eq!(runtime.activated_root.borrow().as_deref(), Some(root));
}

#[test]
fn read_deadline_and_broken_response_cannot_leave_an_exit_barrier() {
    let engine = Mutex::new(None);
    let stopping = AtomicBool::new(false);
    let handlers = Arc::new(AtomicUsize::new(0));
    let request = json!({"request":{"id":"state","command":"broker-state"}});
    for fail_deadline_at in [Some(1), Some(2), None] {
        let mut pipe = MemoryPipe {
            fail_deadline_at,
            fail_write: true,
            ..Default::default()
        };
        assert!(exchange(
            &mut pipe,
            request.clone(),
            &engine,
            &stopping,
            &handlers,
            &MemoryRuntime::default()
        )
        .is_err());
        assert!(pipe.lines().is_empty());
        assert_eq!(
            control(
                &engine,
                &stopping,
                handlers.load(Ordering::Acquire) + 1,
                "broker-update-state",
                ""
            )["ok"],
            true
        );
    }
}

fn empty_pending() -> Pending {
    Arc::new(Mutex::new(std::collections::HashMap::new()))
}

#[test]
fn timed_out_transcription_blocks_idle_shutdown_until_its_terminal_not_cancel_ack() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 57);
    let media = engine
        .submit(json!({"id":"media","command":"transcribe"}))
        .unwrap();
    assert_eq!(worker.recv_request()["id"], "media");
    let error = wait_for_terminal(
        &engine.pending,
        "media",
        media,
        false,
        Duration::ZERO,
        57,
        Instant::now(),
    )
    .unwrap_err();
    assert_eq!(error.stage, "engine_terminal_wait");
    let cancel = engine
        .submit(json!({"id":"cancel","command":"cancel","target_id":"media"}))
        .unwrap();
    assert_eq!(worker.recv_request()["target_id"], "media");
    worker.respond(json!({"id":"cancel","ok":true}));
    assert_eq!(terminal(cancel)["ok"], true);

    let stopping = AtomicBool::new(false);
    let slot = Mutex::new(Some(engine));
    let state = control(&slot, &stopping, 1, "broker-state", "media");
    assert_eq!(state["original_pending"], true);
    assert_eq!(state["active"], 1, "未收到原请求终态，不能报告空闲");
    for command in ["broker-update-state", "broker-update-stop", "broker-force-stop"] {
        assert_eq!(control(&slot, &stopping, 1, command, "media")["ok"], false);
    }
    assert!(!stopping.load(Ordering::Acquire));
    let snapshot = slot
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .submit(json!({"id":"snap","command":"ocr_snapshot"}))
        .unwrap();
    assert_eq!(worker.recv_request()["id"], "snap");
    worker.respond(json!({"id":"media","ok":false,"error_kind":"cancelled"}));
    worker.respond(json!({"id":"snap","ok":true,"text":"截图结果"}));
    assert_eq!(terminal(snapshot)["text"], "截图结果");
    let state = control(&slot, &stopping, 1, "broker-update-stop", "media");
    assert_eq!(state["original_pending"], false);
    assert_eq!(state["stopping"], true);
}

#[test]
fn terminal_timeout_keeps_document_scene_until_late_terminal_and_discards_its_result() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 57);
    let first = engine
        .submit(json!({"id":"doc-1","command":"extract"}))
        .unwrap();
    assert_eq!(worker.recv_request()["id"], "doc-1");
    let error = wait_for_terminal(
        &engine.pending,
        "doc-1",
        first,
        false,
        Duration::ZERO,
        57,
        Instant::now(),
    )
    .unwrap_err();
    assert_eq!(error.stage, "engine_terminal_wait");
    assert!(error.error.contains("尚未确认结束"), "{}", error.error);
    let busy = engine
        .submit(json!({"id":"doc-2","command":"extract"}))
        .expect_err("未确认结束时不能并发处理下一份文档");
    assert!(busy.contains("上一个请求尚未确认结束"), "{busy}");

    // 同一输出流中，查询应答证明先到的文档终态已经处理，无需轮询或休眠。
    let formats = engine.submit(json!({"id":"fmt","command":"formats"})).unwrap();
    assert_eq!(worker.recv_request()["id"], "fmt");
    worker.respond(json!({"id":"doc-1","ok":true,"document":{"content":"旧结果"}}));
    worker.respond(json!({"id":"fmt","ok":true,"formats":[]}));
    assert_eq!(terminal(formats)["formats"], json!([]));
    let second = engine
        .submit(json!({"id":"doc-2","command":"extract"}))
        .unwrap();
    assert_eq!(worker.recv_request()["id"], "doc-2");
    worker.respond(json!({"id":"doc-2","ok":true,"document":{"content":"新结果"}}));
    let response = second
        .recv_timeout(Duration::from_secs(2))
        .expect("新请求应收到自己的终态");
    assert_eq!(response["id"], "doc-2");
    assert_eq!(response["document"]["content"], "新结果");
    assert!(
        engine.pending.lock().unwrap().is_empty(),
        "迟到终态与新终态都必须从登记表移除"
    );
    assert!(
        !engine.broken.load(Ordering::Acquire),
        "迟到终态不能被判为协议异常而导致通信断裂"
    );
    // 场景仍可继续使用，说明释放占用没有拖垮引擎会话。
    let third = engine
        .submit(json!({"id":"doc-3","command":"extract"}))
        .unwrap();
    assert_eq!(worker.recv_request()["id"], "doc-3");
    worker.respond(json!({"id":"doc-3","ok":true,"document":{"content":"第三个"}}));
    assert_eq!(terminal(third)["document"]["content"], "第三个");
}

// 无场景的查询可连续超时，未收尾的查询不能挤占其他请求的队列容量。
#[test]
fn abandoned_tombstones_do_not_exhaust_the_submission_queue() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 61);
    for index in 0..70 {
        let id = format!("query-{index}");
        let receive = engine
            .submit(json!({"id": id, "command":"formats"}))
            .expect("墓碑不占容量，超时后仍可继续登记");
        assert_eq!(worker.recv_request()["id"], id.as_str());
        let error = wait_for_terminal(
            &engine.pending,
            &id,
            receive,
            false,
            Duration::ZERO,
            61,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(error.stage, "engine_terminal_wait");
    }
    assert_eq!(
        engine.pending.lock().unwrap().len(),
        70,
        "墓碑保留 id 唯一性"
    );
    // 墓碑不占容量：文档、截图和查询都能继续提交。
    let document = engine
        .submit(json!({"id":"doc-next","command":"extract"}))
        .expect("墓碑不得让文档场景报队列已满");
    let snapshot = engine
        .submit(json!({"id":"snap","command":"ocr_snapshot"}))
        .expect("墓碑不得让截图场景报队列已满");
    let formats = engine
        .submit(json!({"id":"fmt","command":"formats"}))
        .expect("墓碑不得让查询命令报队列已满");
    assert_eq!(worker.recv_request()["id"], "doc-next");
    assert_eq!(worker.recv_request()["id"], "snap");
    assert_eq!(worker.recv_request()["id"], "fmt");
    // ID 唯一性不因墓碑失效：未确认结束的请求不能被重复使用。
    let duplicate = engine
        .submit(json!({"id":"query-0","command":"formats"}))
        .expect_err("墓碑仍占用原请求 ID");
    assert!(duplicate.contains("ID 重复"), "{duplicate}");
    // 迟到终态仍按 id 丢弃，不串给新请求，也不判通信断裂。
    worker.respond(json!({"id":"query-0","ok":true,"formats":["old"]}));
    worker.respond(json!({"id":"fmt","ok":true,"formats":[]}));
    assert_eq!(terminal(formats)["formats"], json!([]));
    assert_eq!(document.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(snapshot.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(!engine.broken.load(Ordering::Acquire));
}

// 截图 lane 不同：模型 Ready 与取消 ACK 都不是终态，超时不能释放真实终态的等待。
#[test]
fn snapshot_terminal_wait_reads_real_terminal_and_never_releases_on_timeout() {
    let pending = empty_pending();
    let (sender, receiver) = mpsc::channel();
    sender
        .send(json!({"id":"snap","ok":true,"text":"截图文字"}))
        .unwrap();
    let response = wait_for_terminal(
        &pending,
        "snap",
        receiver,
        true,
        Duration::ZERO,
        57,
        Instant::now(),
    )
    .unwrap();
    assert_eq!(response["text"], "截图文字");
    let (sender, receiver) = mpsc::channel();
    drop(sender);
    assert_eq!(
        wait_for_terminal(
            &pending,
            "snap",
            receiver,
            true,
            Duration::ZERO,
            57,
            Instant::now()
        )
        .unwrap_err()
        .stage,
        "engine_terminal_wait"
    );
}

#[test]
fn watchdog_waits_for_terminal_and_delivery_then_retries_failed_engine_reap() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 58);
    let document = engine
        .submit(json!({"id":"doc","command":"extract"}))
        .unwrap();
    let engine = Mutex::new(Some(engine));
    let handlers = Arc::new(AtomicUsize::new(0));
    let mut watchdog = Watchdog::default();
    let started = Instant::now();
    assert!(!watchdog.poll(&engine, true, &handlers, started, || true));
    worker.respond(json!({"id":"doc","ok":true}));
    assert_eq!(terminal(document)["ok"], true);
    let handler = ActiveHandler::new(&handlers);
    assert!(!watchdog.poll(&engine, true, &handlers, started, || true));
    assert!(worker.operations().is_empty());
    drop(handler);
    worker.defer_exit();
    assert!(!watchdog.poll(&engine, true, &handlers, started, || true));
    assert!(engine.lock().unwrap().is_some());
    assert!(!watchdog.poll(&engine, true, &handlers, started, || true));
    assert_eq!(worker.operations(), ["probe", "kill", "probe", "probe"]);
    worker.exit(0);
    assert!(watchdog.poll(&engine, true, &handlers, started, || true));
    assert!(engine.lock().unwrap().is_none());
}

#[test]
fn watchdog_reaps_broken_idle_worker_and_never_signals_stop_with_poisoned_state() {
    let (engine, worker) = fake_engine(Path::new(ROOT), 59);
    break_communication(&engine, &worker);
    let engine = Mutex::new(Some(engine));
    let started = Instant::now();
    let handlers = AtomicUsize::new(0);
    let mut watchdog = Watchdog::default();
    let events = capture(|| {
        assert!(!watchdog.poll(&engine, false, &handlers, started, || false));
    });
    let cleanup = event_named(&events, "xberg_engine_watchdog_terminated");
    assert_eq!(cleanup.get("engine_pid"), Some("59"));
    assert!(engine.lock().unwrap().is_none());
    assert_eq!(worker.operations(), ["probe", "kill", "probe"]);
    let (poisoned, worker) = fake_engine(Path::new(ROOT), 60);
    poison(&poisoned.pending);
    *engine.lock().unwrap() = Some(poisoned);
    for _ in 0..2 {
        assert!(!watchdog.poll(&engine, true, &handlers, started, || false));
    }
    poison(&engine);
    for stopping in [true, false] {
        let mut watchdog = Watchdog::default();
        for _ in 0..2 {
            assert!(!watchdog.poll(&engine, stopping, &handlers, started, || false));
        }
    }
    assert!(worker.operations().is_empty());
}

#[test]
fn hosted_stop_only_retires_after_last_connection_and_reports_reaped_state() {
    let registration = OnceLock::new();
    start_host(&registration, Duration::from_secs(3), |host, ready| {
        assert_eq!(ownership(Some(&host)), Some(false));
        assert_eq!(engine_activity(&host), None);
        std::thread::spawn(move || ready.publish().unwrap());
        Ok(())
    })
    .unwrap();
    let host = registration.get().unwrap();
    assert_eq!(ownership(Some(host)), Some(true));
    assert_eq!(engine_activity(host), Some(false));
    assert!(
        start_host(&registration, Duration::ZERO, |_, _| panic!("不得重复启动"))
            .unwrap_err()
            .contains("已登记")
    );
    let connection = register_connection(host);
    assert!(!retire_idle(Some(host), || false));
    assert!(!host.stopping.load(Ordering::Acquire));
    drop(connection);
    assert!(!retire_idle(Some(host), || true), "已准备维护时不得抢占退休决定");
    assert!(!retire_idle_with(Some(host), || false, || false), "常驻入口已接管");
    assert!(!host.stopping.load(Ordering::Acquire));
    assert!(retire_idle(Some(host), || false));
    assert!(retire_idle(Some(host), || panic!("重复退休只等待已保留的决定")));
    assert!(host.stopping.load(Ordering::Acquire));
    assert!(wait_for_stop(Some(host), Duration::ZERO)
        .unwrap_err()
        .contains("仍在收尾"));
    BrokerOwner::<fn(i32)>::Hosted(Arc::clone(host)).finish();
    wait_for_stop(Some(host), Duration::ZERO).unwrap();
    assert_eq!(engine_activity(host), None);
    poison(&host.engine);
    let _connection = register_connection(host);
    assert!(!retire_idle(Some(host), || false));
}

#[test]
fn failed_host_start_does_not_report_ready() {
    for (launch_error, message) in [(true, "无法启动"), (false, "未就绪")] {
        let registration = OnceLock::new();
        let error = start_host(&registration, Duration::ZERO, |_, _| {
            if launch_error {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(error.contains(message));
        assert_eq!(ownership(registration.get()), Some(false));
    }
}

#[test]
fn listener_retries_busy_and_failed_connect_but_delivers_already_connected_client() {
    let (opened, receiver) = mpsc::sync_channel(1);
    let (confirm, registered) = mpsc::channel();
    confirm.send(()).unwrap();
    let ready = HostStartup { opened, registered };
    let mut opens = [
        Err(io::Error::from_raw_os_error(231)),
        Ok(1),
        Ok(2),
        Ok(3),
        Err(io::Error::from_raw_os_error(5)),
    ]
    .into_iter();
    let waits = Cell::new(0);
    let mut accepted = Vec::new();
    let error = listen(
        || opens.next().unwrap(),
        |client| match client {
            1 => {
                receiver
                    .try_recv()
                    .expect("首个实例创建后应在连接前宣告就绪");
                Err(io::Error::from_raw_os_error(6))
            }
            2 => Err(io::Error::from_raw_os_error(ERROR_PIPE_CONNECTED as i32)),
            _ => Ok(()),
        },
        |client| accepted.push(client),
        Some(ready),
        || {
            waits.set(waits.get() + 1);
            true
        },
    )
    .unwrap_err();
    assert!(error.contains("创建共享管道失败"));
    assert_eq!(waits.get(), 1);
    assert_eq!(accepted, [2, 3]);
    assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected));
}

#[test]
fn broker_start_requires_working_directory_exclusive_lock_and_resume_permission() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("isolated-state");
    let id = || Ok("session".into());
    let name = || Ok("isolated-test".into());
    let denied: fn() -> Result<(), String> = || Err("托盘停止".into());
    let no_listener = |_: &str, _: Instant| panic!("未通过启动检查不得监听");
    let priority = run_broker(
        || Ok(root.clone()),
        id,
        name,
        denied,
        |_| Err(io::ErrorKind::WouldBlock.into()),
        no_listener,
    );
    assert!(
        priority.is_ok(),
        "其他后台持有会话锁时应退出而不是开启第二个监听器"
    );
    let error = run_broker(
        || Ok(root.clone()),
        id,
        name,
        denied,
        |_| Err(io::ErrorKind::PermissionDenied.into()),
        no_listener,
    )
    .unwrap_err();
    assert!(error.contains("共享引擎锁失败"));
    let error = run_broker(
        || Ok(root.clone()),
        id,
        name,
        denied,
        FileExt::try_lock_exclusive,
        no_listener,
    )
    .unwrap_err();
    assert_eq!(error, "托盘停止");
    let error = run_broker(
        || Ok(root.clone()),
        id,
        name,
        || Ok(()),
        FileExt::try_lock_exclusive,
        |name, _| Err(format!("监听中断：{name}")),
    )
    .unwrap_err();
    assert_eq!(error, "监听中断：isolated-test");
    let not_dir = dir.path().join("file");
    File::create(&not_dir).unwrap();
    assert!(run_broker(
        || Ok(not_dir),
        id,
        name,
        denied,
        FileExt::try_lock_exclusive,
        no_listener
    )
    .is_err());
    std::fs::remove_file(root.join("xberg-session.lock")).unwrap();
    std::fs::create_dir(root.join("xberg-session.lock")).unwrap();
    assert!(run_broker(
        || Ok(root),
        id,
        name,
        denied,
        FileExt::try_lock_exclusive,
        no_listener
    )
    .is_err());
}

#[test]
fn inherited_handle_cleanup_leaves_files_and_unknown_handles_untouched() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE};
    let mut closed = Vec::new();
    close_pipes(
        [4, 8, 12, 16].into_iter(),
        |handle| match handle {
            4 => None,
            8 | 16 => Some(FILE_TYPE_PIPE),
            _ => Some(FILE_TYPE_DISK),
        },
        |handle| closed.push(handle),
    );
    assert_eq!(closed, [8, 16]);
}

#[test]
fn inherited_handle_filter_does_not_close_an_isolated_file_or_invalid_handle() {
    use std::io::{Seek, SeekFrom};
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"client output").unwrap();
    close_pipes(
        [0, file.as_raw_handle() as usize].into_iter(),
        live_file_type,
        |_| panic!("探测阶段不得关闭文件或无效句柄"),
    );
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut output = String::new();
    file.read_to_string(&mut output).unwrap();
    assert_eq!(output, "client output");
}

#[test]
fn pipe_policy_is_local_duplex_and_its_acl_allows_only_system_and_owner() {
    use windows_sys::Win32::Security::{
        Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW,
        DACL_SECURITY_INFORMATION,
    };
    let name = r"\\.\pipe\本地夹具";
    let error = open_pipe::<()>(name, |instance| {
        assert_eq!(instance.name.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&instance.name[..instance.name.len() - 1]).unwrap(),
            name
        );
        assert_eq!(instance.access, 3);
        assert_ne!(instance.mode & 8, 0, "必须拒绝远程客户端");
        assert_eq!(instance.instances, 64);
        assert_eq!(instance.security.bInheritHandle, 0);
        let mut acl = std::ptr::null_mut();
        let mut chars = 0;
        // SAFETY: 使用有效描述符与可写输出地址；不创建管道或碰触用户 ACL。
        let converted = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                instance.security.lpSecurityDescriptor,
                1,
                DACL_SECURITY_INFORMATION,
                &raw mut acl,
                &raw mut chars,
            )
        };
        assert_ne!(converted, 0);
        // SAFETY: 转换成功后 acl 指向 chars 个 UTF-16 单元，复制后释放。
        let result = unsafe {
            let acl_text =
                String::from_utf16_lossy(std::slice::from_raw_parts(acl, chars as usize));
            LocalFree(acl.cast());
            acl_text
        };
        let acl = result.trim_end_matches('\0').strip_prefix("D:P").unwrap();
        let mut entries: Vec<_> = acl.split_terminator(')').collect();
        entries.sort_unstable();
        assert_eq!(entries, ["(A;;GA;;;OW", "(A;;GA;;;SY"]);
        Err(io::Error::from_raw_os_error(231))
    })
    .unwrap_err();
    assert_eq!(
        error.raw_os_error(),
        Some(231),
        "释放安全描述符必须保留接入端错误"
    );
}

#[test]
fn request_diagnostics_preserve_safe_correlation_and_distinguish_failed_dispatch_and_delivery() {
    let (engine, _worker) = fake_engine(Path::new(ROOT), 71);
    let engine = Mutex::new(Some(engine));
    let handlers = Arc::new(AtomicUsize::new(0));
    let stopping = AtomicBool::new(false);
    let runtime = MemoryRuntime::default();
    let mut uncertain_delivery = MemoryPipe {
        fail_delivery: true,
        ..Default::default()
    };
    let mut broken_pipe = MemoryPipe {
        fail_write: true,
        ..Default::default()
    };
    let mut state = MemoryPipe::default();
    let events = capture(|| {
        exchange(
            &mut uncertain_delivery,
            json!({"runtime_dir":ROOT,"diagnostic":{"caller_pid":71},
                "request":{"id":"keep-1","command":"keepalive","timeout_ms":321}}),
            &engine,
            &stopping,
            &handlers,
            &runtime,
        )
        .unwrap();
        exchange(
            &mut state,
            json!({"request":{"id":"state-1","command":"broker-state"}}),
            &engine,
            &stopping,
            &handlers,
            &runtime,
        )
        .unwrap();
        stopping.store(true, Ordering::Release);
        let error = exchange(
            &mut broken_pipe,
            json!({"runtime_dir":ROOT,
                "diagnostic":{"parent_operation_id":"parent-1","operation_id":"operation-1","caller_pid":71},
                "request":{"id":"doc-1","command":"extract","timeout_ms":654,
                    "target_id":"private/path","content":"不应写入诊断的正文"}}),
            &engine, &stopping, &handlers, &runtime,
        ).unwrap_err();
        assert!(error.contains("写入失败"));
    });

    let get_request = |name, id| {
        events
            .iter()
            .find(|event| event.is(name) && event.get("request_id") == Some(id))
            .unwrap()
    };
    assert_eq!(
        get_request("xberg_broker_request_started", "keep-1").get("timeout_ms"),
        Some("321")
    );
    let started = get_request("xberg_broker_request_started", "doc-1");
    assert_eq!(started.get("timeout_ms"), Some("654"));
    assert_eq!(started.get("parent_operation_id"), Some("parent-1"));
    assert_eq!(started.get("caller_pid"), Some("71"));
    assert_eq!(started.get("target_request_id"), None);
    let dispatch = event_named(&events, "xberg_broker_dispatch_failed");
    assert_eq!(dispatch.get("stage"), Some("stopping_gate"));
    assert!(dispatch.get("elapsed_ms").is_some());
    let failed = get_request("xberg_broker_request_failed", "doc-1");
    assert_eq!(failed.get("stage"), Some("response_write"));
    assert!(failed.get("elapsed_ms").is_some());
    for id in ["keep-1", "state-1"] {
        let completed = get_request("xberg_broker_request_completed", id);
        assert!(completed.get("elapsed_ms").is_some());
    }
    let flush = event_named(&events, "xberg_broker_response_flush_failed");
    assert_eq!(flush.get("code"), Some("109"));
    assert_eq!(flush.get("caller_pid"), Some("71"));
    assert!(flush.get("elapsed_ms").is_some());
    assert!(event_named(&events, "xberg_broker_response_sent")
        .get("elapsed_ms")
        .is_some());
    assert!(events
        .iter()
        .flat_map(|event| event.0.values())
        .all(|value| {
            !value.contains("private/path") && !value.contains("不应写入诊断的正文")
        }));
    assert_eq!(uncertain_delivery.lines()[0]["ok"], true);
}

#[test]
fn diagnostics_distinguish_timeout_from_disconnect_and_standalone_exit_from_hosted_stop() {
    let events = capture(|| {
        let pending = empty_pending();
        let (_sender, waiting) = mpsc::channel();
        let error = wait_for_terminal(
            &pending,
            "doc-timeout",
            waiting,
            false,
            Duration::ZERO,
            72,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(error.stage, "engine_terminal_wait");
        let (sender, waiting) = mpsc::channel();
        drop(sender);
        let error = wait_for_terminal(
            &pending,
            "snap-closed",
            waiting,
            true,
            Duration::ZERO,
            73,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(error.stage, "engine_terminal_wait");

        let engine = Mutex::new(None::<TestEngine>);
        let mut watchdog = Watchdog::default();
        for hosted in [true, false] {
            assert!(
                watchdog.poll(&engine, true, &AtomicUsize::new(0), Instant::now(), || {
                    hosted
                })
            );
        }
    });
    let terminals: Vec<_> = events
        .iter()
        .filter(|event| event.is("xberg_broker_terminal_wait_failed"))
        .collect();
    assert_eq!(terminals.len(), 2);
    assert_eq!(terminals[0].get("engine_pid"), Some("72"));
    assert_eq!(terminals[0].get("timed_out"), Some("true"));
    assert_eq!(terminals[1].get("engine_pid"), Some("73"));
    assert_eq!(terminals[1].get("timed_out"), Some("false"));
    assert!(terminals
        .iter()
        .all(|event| event.get("elapsed_ms").is_some()));
    let stops: Vec<_> = events
        .iter()
        .filter(|event| event.is("xberg_broker_stopped"))
        .collect();
    assert_eq!(stops.len(), 2);
    assert_eq!(stops[0].get("exit_code"), None);
    assert_eq!(stops[1].get("exit_code"), Some("0"));
    assert!(stops.iter().all(|event| event.get("elapsed_ms").is_some()));
}

#[test]
fn startup_and_listener_diagnostics_report_the_failed_stage_and_original_os_error() {
    let dir = tempfile::tempdir().unwrap();
    let events = capture(|| {
        let failed = run_broker(
            || Ok(dir.path().into()),
            || Ok("trace-lock".into()),
            || Ok("memory".into()),
            || Ok(()),
            |_| Err(io::Error::from_raw_os_error(5)),
            |_, _| panic!("会话锁失败后不得监听"),
        )
        .unwrap_err();
        assert!(failed.contains("共享引擎锁失败"));

        let error = run_broker(
            || Ok(dir.path().into()),
            || Ok("trace-lock".into()),
            || Ok("memory".into()),
            || Ok(()),
            FileExt::try_lock_exclusive,
            |_, _| {
                listen::<()>(
                    || Err(io::Error::from_raw_os_error(6)),
                    |_| Ok(()),
                    |_| {},
                    None,
                    || panic!("非繁忙错误不得重试"),
                )
            },
        )
        .unwrap_err();
        assert!(error.contains("创建共享管道失败"));
    });
    assert_eq!(
        event_named(&events, "xberg_broker_lock_failed").get("error_code"),
        Some("5")
    );
    assert_eq!(
        event_named(&events, "xberg_pipe_create_failed").get("error_code"),
        Some("6")
    );
    let listening = event_named(&events, "xberg_broker_listening");
    assert_eq!(
        listening.get("pid").unwrap().parse::<u32>().unwrap(),
        std::process::id()
    );
    assert!(listening.get("elapsed_ms").is_some());
    let failed: Vec<_> = events
        .iter()
        .filter(|event| event.is("xberg_broker_serve_failed"))
        .collect();
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[0].get("stage"), Some("session_lock"));
    assert_eq!(failed[1].get("stage"), Some("listener"));
    assert!(failed.iter().all(|event| event.get("elapsed_ms").is_some()));
}
