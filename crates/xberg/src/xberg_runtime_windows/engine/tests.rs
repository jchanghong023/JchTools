use super::*;
use std::cell::{Cell, RefCell};
use std::io::Cursor;
use std::os::windows::process::ExitStatusExt;
use std::sync::atomic::AtomicU64;
use std::sync::Barrier;

const RECEIVE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Events {
    next_span: AtomicU64,
    received: Mutex<Vec<HashMap<&'static str, String>>>,
}

#[derive(Clone, Default)]
struct EngineDiagnostics(Arc<Events>);

impl EngineDiagnostics {
    fn collect(&self) -> tracing::dispatcher::DefaultGuard {
        tracing::dispatcher::set_default(&tracing::Dispatch::new(self.clone()))
    }

    fn reports(&self, event: &str, expected: &[(&str, &str)]) {
        let events = self.0.received.lock().expect("日志记录锁");
        assert!(
            events.iter().any(|fields| {
                fields.get("event").map(String::as_str) == Some(event)
                    && expected
                        .iter()
                        .all(|(key, value)| fields.get(key).map(String::as_str) == Some(*value))
            }),
            "诊断应包含 {event} {expected:?}，实际为 {events:?}"
        );
    }

    fn excludes(&self, value: &str) {
        let events = self.0.received.lock().expect("日志记录锁");
        assert!(
            events
                .iter()
                .all(|fields| fields.values().all(|field| !field.contains(value))),
            "引擎诊断不能记录业务载荷"
        );
    }
}

impl tracing::Subscriber for EngineDiagnostics {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(self.0.next_span.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(HashMap<&'static str, String>);

        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name(), value.into());
            }
        }

        if event.metadata().target() == module_path!().trim_end_matches("::tests") {
            let mut fields = Fields(HashMap::new());
            event.record(&mut fields);
            self.0.received.lock().expect("日志记录锁").push(fields.0);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[derive(Default)]
struct ProcessState {
    stdout: Option<mpsc::Sender<Vec<u8>>>,
    exit_code: Option<u32>,
    probe_error: bool,
    kill_error: bool,
    defer_exit: bool,
    wait_error: bool,
    operations: Vec<&'static str>,
}

impl ProcessState {
    fn exit(&mut self, code: u32) {
        self.exit_code = Some(code);
        self.stdout.take();
    }

    fn respond(&self, value: &Value) -> io::Result<()> {
        let mut line = value.to_string().into_bytes();
        line.push(b'\n');
        self.stdout
            .as_ref()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .send(line)
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

pub(in super::super) struct FakeInput {
    state: Arc<Mutex<ProcessState>>,
    requests: mpsc::Sender<Value>,
    capabilities: Option<Value>,
}

impl Write for FakeInput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let request: Value = serde_json::from_slice(bytes)?;
        if request["command"] == "capabilities" {
            if let Some(mut reply) = self.capabilities.clone() {
                reply["id"] = request["id"].clone();
                self.state.lock().expect("进程状态锁").respond(&reply)?;
            }
        }
        let _ = self.requests.send(request);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(in super::super) struct FakeOutput {
    lines: mpsc::Receiver<Vec<u8>>,
    current: Cursor<Vec<u8>>,
}

impl Read for FakeOutput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.current.position() == self.current.get_ref().len() as u64 {
            let Ok(line) = self.lines.recv() else {
                return Ok(0);
            };
            self.current = Cursor::new(line);
        }
        self.current.read(buf)
    }
}

pub(in super::super) struct FakeProcess {
    pid: u32,
    state: Arc<Mutex<ProcessState>>,
    stdin: Option<FakeInput>,
    stdout: Option<FakeOutput>,
    rejects_job: bool,
}

impl EngineProcess for FakeProcess {
    type Input = FakeInput;
    type Output = FakeOutput;
    type Job = ();

    fn id(&self) -> u32 {
        self.pid
    }

    fn attach_job(&self) -> Result<Self::Job, String> {
        if self.rejects_job {
            Err("进程组拒绝绑定".into())
        } else {
            Ok(())
        }
    }

    fn take_stdin(&mut self) -> Option<Self::Input> {
        self.stdin.take()
    }

    fn take_stdout(&mut self) -> Option<Self::Output> {
        self.stdout.take()
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let mut state = self.state.lock().expect("进程状态锁");
        state.operations.push("probe");
        if state.probe_error {
            return Err(io::Error::other("无法查询进程"));
        }
        Ok(state.exit_code.map(ExitStatus::from_raw))
    }

    fn kill(&mut self) -> io::Result<()> {
        let mut state = self.state.lock().expect("进程状态锁");
        state.operations.push("kill");
        if state.kill_error {
            return Err(io::Error::from_raw_os_error(5));
        }
        if !state.defer_exit {
            state.exit(1);
        }
        Ok(())
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        let mut state = self.state.lock().expect("进程状态锁");
        state.operations.push("wait");
        if state.wait_error {
            return Err(io::Error::from_raw_os_error(6));
        }
        let code = state.exit_code.unwrap_or(0);
        state.exit(code);
        Ok(ExitStatus::from_raw(code))
    }
}

impl Drop for FakeProcess {
    fn drop(&mut self) {
        // 模拟拥有者关闭作业句柄时释放输出端，保证测试失败也不会留下读线程。
        self.state.lock().expect("进程状态锁").stdout.take();
    }
}

pub(in super::super) struct FakeWorker {
    state: Arc<Mutex<ProcessState>>,
    requests: mpsc::Receiver<Value>,
}

impl FakeWorker {
    pub(in super::super) fn exit(&self, code: u32) {
        self.state.lock().expect("进程状态锁").exit(code);
    }

    pub(in super::super) fn mark_exited_before_eof(&self) {
        self.state.lock().expect("进程状态锁").exit_code = Some(1);
    }

    pub(in super::super) fn fail_probe(&self) {
        self.state.lock().expect("进程状态锁").probe_error = true;
    }

    pub(in super::super) fn fail_kill(&self) {
        self.state.lock().expect("进程状态锁").kill_error = true;
    }

    pub(in super::super) fn defer_exit(&self) {
        self.state.lock().expect("进程状态锁").defer_exit = true;
    }

    pub(in super::super) fn fail_wait(&self) {
        self.state.lock().expect("进程状态锁").wait_error = true;
    }

    pub(in super::super) fn recv_request(&self) -> Value {
        self.requests
            .recv_timeout(RECEIVE_TIMEOUT)
            .expect("引擎应收到请求")
    }

    pub(in super::super) fn respond(&self, value: Value) {
        self.state
            .lock()
            .expect("进程状态锁")
            .respond(&value)
            .expect("引擎应可写应答");
    }

    pub(in super::super) fn operations(&self) -> Vec<&'static str> {
        self.state.lock().expect("进程状态锁").operations.clone()
    }
}

fn worker_process(pid: u32, capabilities: Option<Value>) -> (FakeProcess, FakeWorker) {
    let (request_tx, requests) = mpsc::channel();
    let (stdout, lines) = mpsc::channel();
    let state = Arc::new(Mutex::new(ProcessState {
        stdout: Some(stdout),
        ..ProcessState::default()
    }));
    let process = FakeProcess {
        pid,
        state: Arc::clone(&state),
        stdin: Some(FakeInput {
            state: Arc::clone(&state),
            requests: request_tx,
            capabilities,
        }),
        stdout: Some(FakeOutput {
            lines,
            current: Cursor::new(Vec::new()),
        }),
        rejects_job: false,
    };
    (process, FakeWorker { state, requests })
}

fn launch(root: &Path, process: FakeProcess) -> Engine<FakeProcess> {
    let state = tempfile::tempdir().expect("隔离状态目录");
    Engine::spawn_with(root, || Ok(()), || Ok(state.path().into()), |_| Ok(process))
        .unwrap_or_else(|error| panic!("替身引擎应能启动：{error}"))
}

pub(in super::super) fn fake_engine(root: &Path, pid: u32) -> (Engine<FakeProcess>, FakeWorker) {
    let (process, worker) = worker_process(pid, None);
    (launch(root, process), worker)
}

pub(in super::super) fn fake_engine_with_capabilities(
    root: &Path,
    pid: u32,
    capabilities: Value,
) -> (Engine<FakeProcess>, FakeWorker) {
    let (process, worker) = worker_process(pid, Some(capabilities));
    (launch(root, process), worker)
}

fn receive(receiver: &mpsc::Receiver<Value>) -> Value {
    receiver
        .recv_timeout(RECEIVE_TIMEOUT)
        .expect("请求应收到终态")
}

pub(in super::super) fn valid_capabilities() -> Value {
    json!({
        "ok": true,
        "commands": ["extract", "ocr_snapshot", "transcribe", "cancel"],
        "protocol_version": 2,
        "cancellation": "cooperative",
        "timeout_ms": true,
        "document_snapshot_concurrent": true,
        "paddle_ocr": true,
        "transcription": true,
        "transcription_streaming_path": true
    })
}

pub(in super::super) fn install_fixture(root: &Path, media: bool) {
    let manifest: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../resources/markdown-assets.json"
    )))
    .expect("读取资产清单");
    for member in manifest["xberg"]["members"]
        .as_array()
        .expect("Xberg 成员清单")
    {
        let name = member["path"].as_str().expect("成员路径");
        if ["engine", "document", "snapshot"]
            .iter()
            .any(|scene| crate::xberg_runtime::asset_for_scenario(name, scene))
            || media && crate::xberg_runtime::asset_for_scenario(name, "media")
        {
            let file = root.join(name);
            std::fs::create_dir_all(file.parent().expect("成员父目录")).expect("夹具子目录");
            std::fs::write(file, []).expect("创建隔离资产夹具");
        }
    }
}

#[test]
fn discovery_checks_entire_snapshot_and_fails_closed_without_session_identity() {
    #[derive(Clone, Copy, Default)]
    struct Snapshot {
        available: bool,
        session_known: bool,
        count: usize,
        index: usize,
    }
    thread_local! {
        static SNAPSHOT: Cell<Snapshot> = Cell::new(Snapshot::default());
    }

    unsafe extern "system" fn snapshot(flags: u32, pid: u32) -> HANDLE {
        if flags == TH32CS_SNAPPROCESS && pid == 0 && SNAPSHOT.get().available {
            std::ptr::dangling_mut()
        } else {
            INVALID_HANDLE_VALUE
        }
    }
    unsafe extern "system" fn current_pid() -> u32 {
        5
    }
    unsafe extern "system" fn session_of(pid: u32, session: *mut u32) -> i32 {
        let resolved = match pid {
            5 if !SNAPSHOT.get().session_known => None,
            5 | 9 => Some(22),
            7 => Some(23),
            _ => None, // 进程可能在快照与会话查询之间退出。
        };
        if let Some(resolved) = resolved {
            // SAFETY: 扫描器传入待写的有效会话变量。
            unsafe { session.write(resolved) };
            1
        } else {
            0
        }
    }
    unsafe extern "system" fn enumerate(_: HANDLE, entry: *mut PROCESSENTRY32W) -> i32 {
        let mut snapshot = SNAPSHOT.get();
        if snapshot.index == snapshot.count {
            return 0;
        }
        // SAFETY: 扫描器独占该输出结构，且按 Win32 API 规范填写长度。
        let entry = unsafe { &mut *entry };
        if entry.dwSize as usize != std::mem::size_of_val(entry) {
            return 0;
        }
        let rows = [
            (6, "xberg.exe-helper"),
            (7, "XBERG.exe"),
            (8, "xberg.exe"),
            (9, "xberg.exe"),
        ];
        let (pid, executable) = rows[snapshot.index];
        snapshot.index += 1;
        SNAPSHOT.set(snapshot);
        entry.th32ProcessID = pid;
        entry.szExeFile.fill(0);
        for (output, input) in entry.szExeFile.iter_mut().zip(executable.encode_utf16()) {
            *output = input;
        }
        1
    }
    let catalog = ProcessCatalog {
        snapshot,
        current_pid,
        query_session: session_of,
        first: enumerate,
        next: enumerate,
    };
    for (has_snapshot, session_known, compatible_rows, expected) in [
        (false, false, 0, Some("无法检查已有 Xberg 进程")),
        (true, false, 0, Some("无法确认当前登录会话")),
        (true, true, 0, None),
        (true, true, 3, None),
        (true, true, 4, Some("已有 Xberg（PID 9）")),
    ] {
        SNAPSHOT.set(Snapshot {
            available: has_snapshot,
            session_known,
            count: compatible_rows,
            index: 0,
        });
        let error = scan_session_processes(&catalog, |_| ()).err();
        match expected {
            Some(expected) => {
                let error = error.expect("无法排除同会话旧实例时必须拒绝启动");
                assert!(error.contains(expected), "{error}");
            }
            None => assert!(error.is_none(), "其他会话或已退出进程不应阻止启动"),
        }
    }
}

#[test]
fn existing_engine_guard_refuses_only_xberg_in_the_current_session() {
    let xberg: Vec<_> = "XBerg.EXE\0ignored".encode_utf16().collect();
    let other: Vec<_> = "xberg.exe-helper".encode_utf16().collect();
    reject_session_engine(19, &other, 7, |_| panic!("不应查询无关进程"))
        .expect("文件名必须完全匹配");
    reject_session_engine(19, &xberg, 7, |_| Some(8)).expect("不影响其他会话");
    reject_session_engine(19, &xberg, 7, |_| None).expect("已退出进程不占当前会话");
    let error = Engine::<FakeProcess>::spawn_with(
        Path::new("isolated-engine"),
        || reject_session_engine(19, &xberg, 7, |_| Some(7)),
        || panic!("已有引擎时不应接触状态目录"),
        |_| panic!("已有引擎时禁止创建副本"),
    )
    .err()
    .expect("同会话旧实例拒绝第二次启动");
    assert!(
        error.contains("PID 19") && error.contains("无法接管"),
        "{error}"
    );
}

#[test]
fn spawn_preserves_offline_settings_and_degrades_only_perf_collection() {
    let diagnostics = EngineDiagnostics::default();
    let _logs = diagnostics.collect();
    let root = tempfile::tempdir().expect("隔离运行目录");
    let state = tempfile::tempdir().expect("隔离状态目录");
    let perf_logs = state.path().join("perf-logs");
    std::fs::write(&perf_logs, "其他数据").expect("阻止性能目录创建");
    let (process, worker) = worker_process(47, None);
    let engine = Engine::spawn_with(
        root.path(),
        || Ok(()),
        || Ok(state.path().into()),
        |command| {
            let vars: HashMap<_, _> = command
                .get_envs()
                .map(|(key, value)| (key.to_str().expect("环境变量名"), value.map(Path::new)))
                .collect();
            assert_eq!(vars["HF_HUB_OFFLINE"], Some(Path::new("1")));
            assert_eq!(vars["XBERG_ORT_EP"], Some(Path::new("cpu")));
            assert_eq!(vars["XBERG_SNAPSHOT_MODEL_DIR"], None);
            assert_eq!(vars["XBERG_SNAPSHOT_DEBUG_CROPS"], None);
            assert_eq!(
                vars["XBERG_CACHE_DIR"],
                Some(state.path().join("xberg-cache").as_path())
            );
            assert_eq!(
                vars["XBERG_PERF_LOG_DIR"],
                Some(root.path().join("xberg.exe/perf-disabled").as_path())
            );
            Ok(process)
        },
    )
    .unwrap_or_else(|error| panic!("性能日志不可用不应阻断业务：{error}"));
    let waiter = engine
        .submit(json!({"id":"ping","command":"keepalive"}))
        .expect("提交探活");
    assert_eq!(worker.recv_request()["id"], "ping");
    worker.respond(json!({"id":"ping","ok":true}));
    assert_eq!(receive(&waiter)["ok"], true);
    assert_eq!(
        std::fs::read_to_string(perf_logs).expect("原数据仍可用"),
        "其他数据"
    );
    diagnostics.reports("xberg_engine_spawn_completed", &[("engine_pid", "47")]);
    diagnostics.reports(
        "xberg_performance_log_disabled",
        &[("stage", "perf_log_directory")],
    );
}

#[test]
fn spawn_errors_keep_distinct_context_and_attempt_job_attach_cleanup() {
    let diagnostics = EngineDiagnostics::default();
    let _logs = diagnostics.collect();
    let root = Path::new("isolated-engine");
    let state = tempfile::tempdir().expect("隔离状态目录");
    let state_dir = || Ok(state.path().into());
    let failed = Engine::<FakeProcess>::spawn_with(
        root,
        || Ok(()),
        || Err("共享状态目录不可用".into()),
        |_| panic!("状态目录配置失败不得创建进程"),
    );
    assert_eq!(failed.err().as_deref(), Some("共享状态目录不可用"));
    let failed = Engine::<FakeProcess>::spawn_with(
        root,
        || Ok(()),
        state_dir,
        |_| Err(io::Error::other("启动被拒")),
    );
    assert_eq!(
        failed.err().as_deref(),
        Some("共享 Xberg 启动失败：启动被拒")
    );
    for cleanup_fails in [false, true] {
        let (mut process, worker) = worker_process(20, None);
        process.rejects_job = true;
        if cleanup_fails {
            worker.fail_kill();
            worker.fail_wait();
        }
        let failed = Engine::spawn_with(root, || Ok(()), state_dir, |_| Ok(process));
        assert_eq!(failed.err().as_deref(), Some("进程组拒绝绑定"));
        assert_eq!(
            worker.operations(),
            ["kill", "wait"],
            "绑定失败也必须尝试终结并回收"
        );
        if cleanup_fails {
            diagnostics.reports(
                "xberg_engine_kill_failed",
                &[
                    ("stage", "job_attach_cleanup"),
                    ("engine_pid", "20"),
                    ("error_code", "5"),
                ],
            );
            diagnostics.reports(
                "xberg_engine_wait_failed",
                &[
                    ("stage", "job_attach_cleanup"),
                    ("engine_pid", "20"),
                    ("error_code", "6"),
                ],
            );
        } else {
            diagnostics.reports(
                "xberg_engine_exited",
                &[("stage", "job_attach_cleanup"), ("exit_code", "1")],
            );
        }
    }
    for remove_stdin in [false, true] {
        let (mut process, _worker) = worker_process(21, None);
        let expected = if remove_stdin {
            process.stdin.take();
            "Xberg stdin 缺失"
        } else {
            process.stdout.take();
            "Xberg stdout 缺失"
        };
        let failed = Engine::spawn_with(root, || Ok(()), state_dir, |_| Ok(process));
        assert_eq!(failed.err().as_deref(), Some(expected));
    }
    for stage in ["startup_config", "spawn", "job_attach", "stdio_setup"] {
        diagnostics.reports("xberg_engine_spawn_failed", &[("stage", stage)]);
    }
}

#[test]
fn process_job_must_enable_kill_on_close_before_assigning_the_child() {
    use windows_sys::Win32::System::JobObjects::{
        JobObjectExtendedLimitInformation, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    thread_local! {
        static FAILURE: Cell<Option<&'static str>> = const { Cell::new(None) };
        static PROTECTED: Cell<bool> = const { Cell::new(false) };
    }
    unsafe extern "system" fn create(
        attributes: *const SECURITY_ATTRIBUTES,
        name: *const u16,
    ) -> HANDLE {
        if attributes.is_null() && name.is_null() && FAILURE.get() != Some("job_create") {
            std::ptr::dangling_mut()
        } else {
            std::ptr::null_mut()
        }
    }
    unsafe extern "system" fn configure(
        _: HANDLE,
        class: JOBOBJECTINFOCLASS,
        data: *const std::ffi::c_void,
        size: u32,
    ) -> i32 {
        if class != JobObjectExtendedLimitInformation
            || size as usize != std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()
            || FAILURE.get() == Some("job_configure")
        {
            return 0;
        }
        // SAFETY: 生产代码为这一信息类提供有效的完整配置结构。
        let limits = unsafe { &*data.cast::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() };
        let protected =
            limits.BasicLimitInformation.LimitFlags == JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        PROTECTED.set(protected);
        i32::from(protected)
    }
    unsafe extern "system" fn assign(_: HANDLE, _: HANDLE) -> i32 {
        i32::from(PROTECTED.get() && FAILURE.get() != Some("job_assign"))
    }

    let api = JobApi {
        create,
        configure,
        assign,
    };

    struct Lease<'a>(&'a Cell<bool>);
    impl Drop for Lease<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    for (failure, expected) in [
        (Some("job_create"), Some("无法创建共享引擎进程组")),
        (Some("job_configure"), Some("无法配置共享引擎进程组")),
        (Some("job_assign"), Some("无法将共享引擎加入进程组")),
        (None, None),
    ] {
        let diagnostics = EngineDiagnostics::default();
        let _logs = diagnostics.collect();
        FAILURE.set(failure);
        PROTECTED.set(false);
        let closed = Cell::new(false);
        let result = bind_owned_job(
            &api,
            13,
            std::ptr::dangling_mut(),
            |_| Lease(&closed),
            || io::Error::from_raw_os_error(5),
        );
        assert_eq!(result.as_ref().err().map(String::as_str), expected);
        if let Some(stage) = failure {
            diagnostics.reports(
                "xberg_engine_job_failed",
                &[("stage", stage), ("error_code", "5")],
            );
            assert_eq!(
                closed.get(),
                stage != "job_create",
                "配置或绑定失败必须释放作业句柄"
            );
        } else {
            assert!(!closed.get(), "成功后作业应一直由引擎持有");
            drop(result);
            assert!(closed.get(), "代理释放作业后才能回收组内进程");
        }
    }
}

#[test]
fn unreaped_engine_keeps_its_slot_on_probe_kill_and_wait_errors() {
    let diagnostics = EngineDiagnostics::default();
    let _logs = diagnostics.collect();
    let root = Path::new("isolated-engine");
    for (injected, expected, steps) in [
        (
            FakeWorker::fail_probe as fn(&FakeWorker),
            "查询旧引擎退出失败",
            &["probe"][..],
        ),
        (
            FakeWorker::fail_kill,
            "停止旧共享引擎失败",
            &["probe", "kill"][..],
        ),
        (
            FakeWorker::fail_wait,
            "等待旧共享引擎退出失败",
            &["probe", "kill", "wait"][..],
        ),
    ] {
        let (engine, worker) = fake_engine(root, 30);
        let mut slot = Some(engine);
        injected(&worker);
        let error = stop_owned_engine(&mut slot, "test_shutdown").expect_err("回收失败必须可见");
        assert!(error.contains(expected), "{error}");
        assert_eq!(slot.as_ref().expect("旧引擎未回收").child.id(), 30);
        assert_eq!(worker.operations(), steps);
        // 明确观察到旧进程退出后，才允许丢弃原槽。
        worker.state.lock().expect("进程状态锁").probe_error = false;
        worker.exit(6);
        stop_owned_engine(&mut slot, "observed_exit").expect("已退出可回收");
        assert!(slot.is_none());
    }
    diagnostics.reports(
        "xberg_engine_kill_failed",
        &[
            ("reason", "test_shutdown"),
            ("engine_pid", "30"),
            ("error_code", "5"),
        ],
    );
    diagnostics.reports(
        "xberg_engine_wait_failed",
        &[
            ("reason", "test_shutdown"),
            ("engine_pid", "30"),
            ("error_code", "6"),
        ],
    );
    diagnostics.reports(
        "xberg_engine_exited",
        &[
            ("reason", "observed_exit"),
            ("engine_pid", "30"),
            ("exit_code", "6"),
        ],
    );
}

#[test]
fn concurrent_document_claims_share_one_lane_without_blocking_snapshot() {
    let diagnostics = EngineDiagnostics::default();
    let _logs = diagnostics.collect();
    let (engine, worker) = fake_engine(Path::new("isolated-engine"), 31);
    let engine = Mutex::new(engine);
    let ready = Barrier::new(3);
    let dispatcher = tracing::dispatcher::get_default(Clone::clone);
    let (first, second) = std::thread::scope(|s| {
        let submit = |command: &'static str| {
            let _logs = tracing::dispatcher::set_default(&dispatcher);
            ready.wait();
            engine
                .lock()
                .expect("引擎槽锁")
                .submit(json!({"id":command,"command":command}))
        };
        let a = s.spawn(move || submit("extract"));
        let b = s.spawn(move || submit("transcribe"));
        ready.wait();
        (
            a.join().expect("文档提交线程"),
            b.join().expect("媒体提交线程"),
        )
    });
    let (id, doc, busy) = match (first, second) {
        (Ok(doc), Err(busy)) => ("extract", doc, busy),
        (Err(busy), Ok(doc)) => ("transcribe", doc, busy),
        pair => panic!("文档/媒体同 lane 只能有一个赢家：{pair:?}"),
    };
    let engine = engine.into_inner().unwrap_or_else(|_| panic!("引擎槽锁"));
    assert!(busy.contains("上一个请求尚未确认结束"), "{busy}");
    let snapshot = engine
        .submit(json!({"id":"snapshot","command":"ocr_snapshot"}))
        .expect("截图 lane 独立");
    assert!(engine
        .submit(json!({"id":"snapshot","command":"keepalive"}))
        .expect_err("同 ID 不得替换截图接收端")
        .contains("ID 重复"));
    let cancel = engine
        .submit(json!({"id":"cancel","command":"cancel","target_id":id}))
        .expect("任务执行时可取消");
    assert_eq!(worker.recv_request()["id"], id);
    assert_eq!(worker.recv_request()["id"], "snapshot");
    assert_eq!(worker.recv_request()["target_id"], id);
    worker.respond(json!({"id":"cancel","ok":true,"accepted":true}));
    worker.respond(json!({"id":"snapshot","ok":true,"text":"截图正文"}));
    assert_eq!(receive(&cancel)["accepted"], true);
    assert_eq!(receive(&snapshot)["text"], "截图正文");
    assert_eq!(doc.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(engine
        .submit(json!({"id":"next","command":"extract"}))
        .expect_err("取消 ACK 不释放文档 lane")
        .contains("上一个请求"));
    worker.respond(json!({"id":id,"ok":false,"error_kind":"cancelled"}));
    assert_eq!(receive(&doc)["error_kind"], "cancelled");
    let next = engine
        .submit(json!({"id":"next","command":"extract"}))
        .expect("收到终态后可提交下一项");
    assert_eq!(worker.recv_request()["id"], "next");
    let mut slot = Some(engine);
    stop_owned_engine(&mut slot, "test_shutdown").expect("活动引擎成功回收");
    assert!(slot.is_none());
    assert_eq!(receive(&next)["error_kind"], "process_exited");
    assert_eq!(next.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert_eq!(worker.operations(), ["probe", "kill", "wait"]);
    diagnostics.reports(
        "xberg_engine_submit_failed",
        &[("stage", "queue_limit_or_duplicate"), ("pending", "2")],
    );
    diagnostics.reports(
        "xberg_engine_submit_failed",
        &[("stage", "lane_busy"), ("lane", "document")],
    );
    diagnostics.reports(
        "xberg_engine_terminate_started",
        &[("reason", "test_shutdown"), ("engine_pid", "31")],
    );
    diagnostics.reports(
        "xberg_engine_pending_failed",
        &[("error_kind", "process_exited")],
    );
}

#[test]
fn abandoned_cli_retries_after_backpressure_without_preempting_snapshot_or_original_terminal() {
    let (mut engine, worker) = fake_engine(Path::new("isolated"), 83);
    let (outgoing, queue) = mpsc::sync_channel(1);
    engine.outgoing = outgoing;
    let cli = engine.submit_cli(json!({"id":"cli","command":"ocr_snapshot"})).unwrap();
    assert!(!engine.cancel_abandoned("cli", "cli"), "原任务占满队列时须保留取消意图");
    assert_eq!(queue.try_recv().unwrap().0["id"], "cli");
    assert!(engine.cancel_abandoned("cli", "cli"));
    let cancellation = queue.try_recv().unwrap().0;
    assert_eq!(cancellation["target_id"], "cli");
    worker.respond(json!({"id":cancellation["id"],"ok":true,"accepted":true}));

    let screenshot = engine.submit(json!({"id":"snap","command":"ocr_snapshot"})).unwrap();
    assert!(engine.cancel_abandoned("snap", "cli"), "关闭 CLI 连接不能取消截图");
    assert_eq!(queue.try_recv().unwrap().0["id"], "snap");
    assert!(queue.try_recv().is_err(), "没有针对截图的额外取消");
    worker.respond(json!({"id":"snap","ok":true,"text":"截图结果"}));
    assert_eq!(receive(&screenshot)["text"], "截图结果");
    assert_eq!(cli.try_recv(), Err(mpsc::TryRecvError::Empty), "取消回执不结束原请求");

    fail_pending(&engine.pending, &engine.broken);
    assert_eq!(receive(&cli)["error_kind"], "process_exited");
    assert!(engine.cancel_abandoned("cli", "cli"));
    assert!(queue.try_recv().is_err(), "通信断裂后不再向原引擎发取消");
}

#[test]
fn rejected_cancel_leaves_original_request_uncancelled_and_can_be_retried() {
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let broken = AtomicBool::new(false);
    let (outgoing, queue) = mpsc::sync_channel(1);
    let _work = register_submission(
        &pending,
        &broken,
        &outgoing,
        7,
        json!({"id":"snap","command":"ocr_snapshot"}),
    )
    .expect("截图占用 FIFO");
    let cancel = || {
        register_submission(
            &pending,
            &broken,
            &outgoing,
            7,
            json!({"id":"cancel","command":"cancel","target_id":"snap"}),
        )
    };
    let error = cancel().expect_err("FIFO 已满时不能取消");
    assert!(error.contains("队列不可用"));
    assert!(
        !pending.lock().expect("登记表锁")["snap"].cancel_requested,
        "未排队的取消不得授予强退资格"
    );
    assert_eq!(queue.try_recv().expect("队列中仍是原任务").0["id"], "snap");
    let _cancel = cancel().expect("同一取消 ID 可重试，失败不遗留登记");
    assert_eq!(
        queue.try_recv().expect("重试后的取消进入 FIFO").0["target_id"],
        "snap"
    );
    assert!(pending.lock().expect("登记表锁")["snap"].cancel_requested);
}

#[test]
fn pipe_write_failure_reports_failed_request_without_logging_the_document() {
    struct Pipe {
        delivered: mpsc::Sender<Value>,
        written: bool,
    }
    impl Write for Pipe {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.written {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.written = true;
            let value = serde_json::from_slice(bytes)?;
            self.delivered.send(value).expect("保留已写出的请求");
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let diagnostics = EngineDiagnostics::default();
    let _logs = diagnostics.collect();
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let broken = Arc::new(AtomicBool::new(false));
    let (outgoing, incoming) = mpsc::sync_channel(3);
    let private_path = "业务文档-禁止出现在诊断";
    let mut waiters = Vec::new();
    for (id, command) in [
        ("sent", "ocr_snapshot"),
        ("lost", "extract"),
        ("queued", "keepalive"),
    ] {
        let waiter = register_submission(
            &pending,
            &broken,
            &outgoing,
            61,
            json!({"id":id, "command":command, "path":private_path}),
        )
        .expect("三个不同场景均可入队");
        waiters.push((id, waiter));
    }
    let (delivered, output) = mpsc::channel();
    spawn_engine_writer_thread(
        Pipe {
            delivered,
            written: false,
        },
        incoming,
        pending,
        broken,
        61,
    )
    .join()
    .expect("stdin 断裂后终止写线程");

    assert_eq!(output.try_recv().expect("断裂前唯一成功写出")["id"], "sent");
    assert_eq!(output.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    for (id, waiter) in waiters {
        let reply = receive(&waiter);
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error_kind"], "process_exited");
    }
    diagnostics.reports(
        "xberg_engine_submit_started",
        &[("command", "extract"), ("engine_pid", "61")],
    );
    diagnostics.reports(
        "xberg_engine_submit_completed",
        &[("lane", "document"), ("pending", "2")],
    );
    diagnostics.reports(
        "xberg_engine_write_started",
        &[("request_id", "lost"), ("command", "extract")],
    );
    diagnostics.reports(
        "xberg_engine_write_completed",
        &[("request_id", "sent"), ("engine_pid", "61")],
    );
    diagnostics.reports(
        "xberg_engine_write_failed",
        &[("request_id", "lost"), ("stage", "stdin_write")],
    );
    diagnostics.excludes(private_path);
}

#[test]
fn oversized_response_is_recoverable_only_if_it_identifies_a_pending_request() {
    use super::super::message::read_engine_response_with_limit;

    for id in [Some("document"), Some("stale"), None] {
        let diagnostics = EngineDiagnostics::default();
        let _logs = diagnostics.collect();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let broken = Arc::new(AtomicBool::new(false));
        let (outgoing, _incoming) = mpsc::sync_channel(2);
        let submit = |id, command| {
            register_submission(
                &pending,
                &broken,
                &outgoing,
                19,
                json!({"id":id,"command":command}),
            )
            .expect("登记不同场景")
        };
        let document = submit("document", "extract");
        let screenshot = submit("screenshot", "ocr_snapshot");
        let mut large = json!({"content":{"id":"screenshot","text":"x".repeat(128)}});
        if let Some(id) = id {
            large["id"] = json!(id);
        }
        let stream =
            format!("{large}\n{{\"id\":\"screenshot\",\"ok\":true,\"text\":\"完整应答\"}}\n");
        let reader = spawn_engine_reader_with(
            Cursor::new(stream.into_bytes()),
            pending,
            Arc::clone(&broken),
            Arc::new(AtomicBool::new(false)),
            19,
            |reader| read_engine_response_with_limit(reader, 96),
        );
        let doc = receive(&document);
        let snap = receive(&screenshot);
        reader.join().expect("读线程处理完输入");
        assert_eq!(doc["id"], "document");
        assert_eq!(snap["id"], "screenshot");
        if id == Some("document") {
            assert_eq!(doc["error_kind"], "response_too_large");
            assert_eq!(snap["text"], "完整应答", "超限行必须排清而不是误伤截图");
            diagnostics.reports(
                "xberg_engine_response_failed",
                &[
                    ("stage", "message_limit"),
                    ("request_id", "document"),
                    ("engine_pid", "19"),
                ],
            );
        } else {
            assert_eq!(doc["error_kind"], "process_exited");
            assert_eq!(
                snap["error_kind"], "process_exited",
                "未知或缺失顶层 ID 必须断开通信"
            );
            diagnostics.reports(
                "xberg_engine_response_failed",
                &[("stage", "message_limit_unmapped"), ("engine_pid", "19")],
            );
            diagnostics.reports(
                "xberg_engine_communication_broken",
                &[("pending_count", "2")],
            );
        }
        assert!(broken.load(Ordering::Acquire));
    }
}

#[test]
fn truncated_stdout_fails_waiters_even_if_another_client_abandoned_its_request() {
    let diagnostics = EngineDiagnostics::default();
    let _logs = diagnostics.collect();
    let (engine, worker) = fake_engine(Path::new("isolated-engine"), 20);
    let abandoned = engine
        .submit(json!({"id":"gone","command":"keepalive"}))
        .expect("登记探活");
    let waiting = engine
        .submit(json!({"id":"doc","command":"extract"}))
        .expect("登记文档");
    drop(abandoned);
    {
        let state = worker.state.lock().expect("进程状态锁");
        state
            .stdout
            .as_ref()
            .expect("输出尚未关闭")
            .send(br#"{"id":"doc","ok":true"#.to_vec())
            .expect("送入半行");
    }
    worker.exit(3);
    let error = receive(&waiting);
    assert_eq!(error["id"], "doc");
    assert_eq!(error["error_kind"], "process_exited", "半行不能误报成功");
    assert!(engine
        .submit(json!({"id":"late","command":"keepalive"}))
        .expect_err("断裂引擎不再接受任务")
        .contains("通信已中断"));
    diagnostics.reports(
        "xberg_engine_response_failed",
        &[("stage", "stdout_read"), ("engine_pid", "20")],
    );
    diagnostics.reports(
        "xberg_engine_response_delivery_failed",
        &[("stage", "broker_receiver_closed")],
    );
}

#[test]
fn migration_never_changes_source_while_scene_is_active() {
    let (engine, worker) = fake_engine(Path::new("old-engine"), 89);
    let mut slot = Some(engine);
    let job = slot
        .as_ref()
        .expect("现有引擎")
        .submit(json!({"id":"active","command":"ocr_snapshot"}))
        .expect("提交截图");
    let result = activate_runtime_with(
        &mut slot,
        Path::new("missing-target"),
        false,
        RECEIVE_TIMEOUT,
        |_| panic!("有在途任务不得启动替代进程"),
        |_| panic!("有在途任务不得提交来源"),
    );
    assert!(result
        .expect_err("任务未结束时拒绝迁移")
        .contains("任务尚未结束"));
    assert!(worker.operations().is_empty());
    assert_eq!(worker.recv_request()["id"], "active");
    worker.respond(json!({"id":"active","ok":true,"text":"保留现有任务"}));
    assert_eq!(receive(&job)["text"], "保留现有任务");
}

#[test]
fn activation_reuses_live_same_root_only_after_handshake() {
    let root = tempfile::tempdir().expect("隔离运行目录");
    install_fixture(root.path(), true);
    let (engine, worker) = fake_engine_with_capabilities(root.path(), 89, valid_capabilities());
    let mut slot = Some(engine);
    let saved_root = RefCell::new(None);
    let result = activate_runtime_with(
        &mut slot,
        root.path(),
        true,
        RECEIVE_TIMEOUT,
        |_| panic!("同根健康引擎不能重启"),
        |saved| {
            assert_eq!(worker.recv_request()["command"], "capabilities");
            saved_root.replace(Some(saved.to_path_buf()));
            Ok(())
        },
    )
    .expect("同根能力及媒体资产有效，应提交来源");
    assert_eq!(saved_root.into_inner().as_deref(), Some(root.path()));
    assert_eq!(result["jchtools_xberg_pid"], 89);
    assert_eq!(worker.operations(), ["probe"]);
}

#[test]
fn activation_replaces_same_root_only_after_broken_worker_is_reaped() {
    let diagnostics = EngineDiagnostics::default();
    let _logs = diagnostics.collect();
    let root = tempfile::tempdir().expect("隔离运行目录");
    install_fixture(root.path(), false);
    let (engine, worker) = fake_engine(root.path(), 90);
    let pending = engine
        .submit(json!({"id":"active","command":"keepalive"}))
        .expect("登记探活");
    worker.respond(json!({"id":"unknown","ok":true}));
    assert_eq!(receive(&pending)["error_kind"], "process_exited");

    let mut slot = Some(engine);
    worker.fail_kill();
    let error = activate_runtime_with(
        &mut slot,
        root.path(),
        false,
        RECEIVE_TIMEOUT,
        |_| panic!("旧引擎仍存活，不得创建副本"),
        |_| panic!("旧引擎失联且未退出，不得提交来源"),
    )
    .expect_err("回收失败影响替代");
    assert!(error.contains("停止旧共享引擎失败"), "{error}");
    assert_eq!(slot.as_ref().expect("旧引擎保持所有权").child.id(), 90);

    worker.exit(5);
    let response = activate_runtime_with(
        &mut slot,
        root.path(),
        false,
        RECEIVE_TIMEOUT,
        |root| Ok(fake_engine_with_capabilities(root, 91, valid_capabilities()).0),
        |saved| {
            assert_eq!(saved, root.path());
            Ok(())
        },
    )
    .expect("确认旧进程退出后可替换");
    assert_eq!(response["jchtools_xberg_pid"], 91);
    assert_eq!(worker.operations(), ["probe", "kill", "probe"]);
    diagnostics.reports(
        "xberg_engine_response_failed",
        &[
            ("stage", "response_id_unknown"),
            ("response_id_bytes", "7"),
            ("engine_pid", "90"),
        ],
    );
}

#[test]
fn missing_media_capability_rolls_back_to_old_root_after_reaping_target() {
    let old = tempfile::tempdir().expect("隔离旧运行目录");
    let target = tempfile::tempdir().expect("隔离新运行目录");
    install_fixture(old.path(), true);
    install_fixture(target.path(), true);
    let (old_engine, old_worker) = fake_engine(old.path(), 50);
    let mut slot = Some(old_engine);
    let mut capabilities = valid_capabilities();
    capabilities["transcription_streaming_path"] = json!(false);
    let (target_process, target_worker) = worker_process(51, Some(capabilities));
    let mut target_process = Some(target_process);
    let error = activate_runtime_with(
        &mut slot,
        target.path(),
        false,
        RECEIVE_TIMEOUT,
        |root| {
            if root == target.path() {
                assert_eq!(old_worker.operations(), ["probe", "kill", "wait"]);
                return Ok(launch(root, target_process.take().expect("目标仅启动一次")));
            }
            assert_eq!(root, old.path());
            assert_eq!(target_worker.operations(), ["probe", "kill", "wait"]);
            Ok(fake_engine(root, 52).0)
        },
        |_| panic!("不能提交降级的媒体来源"),
    )
    .expect_err("旧根媒体可用时，不允许切换到不支持流式转录的引擎");
    assert!(
        error.contains("原配置保留") && error.contains("流式路径"),
        "{error}"
    );
    let restored = slot.expect("旧引擎已恢复");
    assert_eq!(restored.root, old.path());
    assert_eq!(restored.child.id(), 52);
}

#[test]
fn migration_reports_target_reap_and_old_root_restart_failures() {
    let old = tempfile::tempdir().expect("隔离旧运行目录");
    let target = tempfile::tempdir().expect("隔离新运行目录");
    install_fixture(target.path(), false);
    for cannot_kill in [true, false] {
        let mut slot = Some(fake_engine(old.path(), 53).0);
        let (target_process, worker) = worker_process(54, Some(valid_capabilities()));
        let mut target_process = Some(target_process);
        if cannot_kill {
            worker.fail_kill();
        }
        let error = activate_runtime_with(
            &mut slot,
            target.path(),
            false,
            RECEIVE_TIMEOUT,
            |root| {
                if root == target.path() {
                    return Ok(launch(root, target_process.take().expect("目标仅启动一次")));
                }
                assert!(!cannot_kill, "目标未退出，不得启动旧根副本");
                assert_eq!(worker.operations(), ["probe", "kill", "wait"]);
                Err("旧引擎不可启动".into())
            },
            |_| Err("写入来源失败".into()),
        )
        .expect_err("来源持久化失败需要回滚");
        assert!(error.contains("写入来源失败"), "{error}");
        if cannot_kill {
            assert!(
                error.contains("回收迁移目标失败") && error.contains("原配置未更改"),
                "{error}"
            );
            assert_eq!(slot.as_ref().expect("回收失败须保留所有权").child.id(), 54);
        } else {
            assert!(error.contains("旧引擎恢复失败：旧引擎不可启动"), "{error}");
            assert!(slot.is_none());
        }
    }
}

#[test]
fn migration_save_failure_restores_media_on_the_old_root() {
    let old = tempfile::tempdir().expect("隔离旧运行目录");
    let target = tempfile::tempdir().expect("隔离新运行目录");
    install_fixture(old.path(), true);
    install_fixture(target.path(), true);
    let (old_engine, old_worker) = fake_engine(old.path(), 55);
    let (target_process, target_worker) = worker_process(56, Some(valid_capabilities()));
    let (restored_process, restored_worker) = worker_process(57, None);
    let mut target_process = Some(target_process);
    let mut restored_process = Some(restored_process);
    let mut slot = Some(old_engine);

    let error = activate_runtime_with(
        &mut slot,
        target.path(),
        true,
        RECEIVE_TIMEOUT,
        |root| {
            if root == target.path() {
                assert_eq!(old_worker.operations(), ["probe", "kill", "wait"]);
                return Ok(launch(root, target_process.take().expect("目标仅启动一次")));
            }
            assert_eq!(root, old.path());
            assert_eq!(target_worker.operations(), ["probe", "kill", "wait"]);
            Ok(launch(
                root,
                restored_process.take().expect("旧目录仅恢复一次"),
            ))
        },
        |root| {
            assert_eq!(root, target.path());
            assert_eq!(target_worker.recv_request()["command"], "capabilities");
            Err("写入来源失败".into())
        },
    )
    .expect_err("保存失败不得报告迁移成功");
    assert!(
        error.contains("原配置保留") && error.contains("写入来源失败"),
        "{error}"
    );

    let restored = slot.expect("迁移保存失败后必须恢复服务");
    assert_eq!(restored.root, old.path());
    let response = restored
        .submit(json!({"id":"media-after-rollback","command":"transcribe"}))
        .expect("旧目录仍可受理转录");
    assert_eq!(restored_worker.recv_request()["command"], "transcribe");
    restored_worker.respond(json!({
        "id":"media-after-rollback","ok":true,"markdown":"旧目录转录结果"
    }));
    assert_eq!(receive(&response)["markdown"], "旧目录转录结果");
}

#[test]
fn activation_refuses_candidate_that_lost_communication_before_the_handshake() {
    let root = tempfile::tempdir().expect("隔离运行目录");
    install_fixture(root.path(), false);
    let (engine, worker) = fake_engine(root.path(), 81);
    let wait = engine
        .submit(json!({"id":"ping","command":"keepalive"}))
        .expect("探活已入队");
    // 启动过程中若收到无对应请求的响应，不能把候选引擎登记为可用来源。
    worker.respond(json!({"id":"unsolicited","ok":true}));
    assert_eq!(receive(&wait)["error_kind"], "process_exited");
    let mut candidate = Some(engine);
    let mut slot = None;
    let error = activate_runtime_with(
        &mut slot,
        root.path(),
        false,
        RECEIVE_TIMEOUT,
        |_| Ok(candidate.take().expect("目标仅启动一次")),
        |_| panic!("未完成能力握手不得提交来源"),
    )
    .expect_err("候选引擎失联必须停止迁移");
    assert!(
        error.contains("原配置保留") && error.contains("通信已中断"),
        "{error}"
    );
    assert!(slot.is_none());
    assert_eq!(worker.operations(), ["probe", "kill", "wait"]);
}

#[test]
fn activation_timeout_reaps_candidate_without_saving_source() {
    let root = tempfile::tempdir().expect("隔离运行目录");
    install_fixture(root.path(), false);
    let (engine, worker) = fake_engine(root.path(), 82);
    let mut candidate = Some(engine);
    let mut slot = None;
    let error = activate_runtime_with(
        &mut slot,
        root.path(),
        false,
        Duration::ZERO,
        |_| Ok(candidate.take().expect("目标仅启动一次")),
        |_| panic!("未握手不得提交来源"),
    )
    .expect_err("无能力应答，拒绝激活");
    assert!(error.contains("能力握手失败"), "{error}");
    assert!(slot.is_none());
    assert_eq!(worker.operations(), ["probe", "kill", "wait"]);
}
