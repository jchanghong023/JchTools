#![allow(clippy::unwrap_used)]
use super::*;
use std::{cell::{Cell, RefCell}, ffi::OsStr, rc::Rc, time::Instant};

const DESKTOP: u32 = 10;
const LAUNCHER: u32 = 20;
const INSTALLER: u32 = 21;
const KEEPER: u32 = 22;
const HOST: u32 = 30;
const CLI: u32 = 40;

#[derive(Clone)]
struct Process { id: u32, image: PathBuf, same_session: bool }
struct Lease(Rc<Cell<usize>>);
impl Drop for Lease {
    fn drop(&mut self) { self.0.set(self.0.get() - 1); }
}

type ExitObserver = dyn FnMut(Duration) -> Result<bool, String>;
struct Fixture {
    _temp: tempfile::TempDir,
    running: PathBuf,
    cli: PathBuf,
    package: PathBuf,
    current: Cell<u32>,
    processes: RefCell<Vec<Process>>,
    gate: Rc<Cell<usize>>,
    parent: Cell<u32>,
    launcher: Cell<u32>,
    clock: Cell<Instant>,
    on_wait: RefCell<Option<Box<dyn FnOnce()>>>,
    installer_exit: RefCell<Option<Box<ExitObserver>>>,
    keeper_exited: Cell<bool>,
    host_exited: Cell<bool>,
    allow_termination: Cell<bool>,
    terminated: Cell<Option<u32>>,
    host_reply: RefCell<Option<String>>,
    host_requests: RefCell<Vec<(u32, String)>>,
    foreground_busy: Cell<bool>,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let running = fs::canonicalize(temp.path()).unwrap();
        let cli = running.join("WindowsApps/jchocr.exe");
        let package = running.join("updater.exe");
        fs::create_dir(cli.parent().unwrap()).unwrap();
        for file in [&running.join(DESKTOP_EXE), &cli, &package] {
            fs::write(file, b"isolated fixture").unwrap();
        }
        let fixture = Self {
            _temp: temp, running, cli, package, current: Cell::new(DESKTOP), processes: RefCell::new(Vec::new()),
            gate: Rc::new(Cell::new(0)), parent: Cell::new(INSTALLER), launcher: Cell::new(LAUNCHER),
            clock: Cell::new(Instant::now()), on_wait: RefCell::new(None), installer_exit: RefCell::new(None),
            keeper_exited: Cell::new(false), host_exited: Cell::new(false), host_reply: RefCell::new(None),
            allow_termination: Cell::new(false), terminated: Cell::new(None),
            host_requests: RefCell::new(Vec::new()), foreground_busy: Cell::new(false),
        };
        fixture.process(DESKTOP, fixture.running.join(DESKTOP_EXE), true);
        fixture.process(LAUNCHER, fixture.package.clone(), true);
        fixture.process(INSTALLER, fixture.running.join("Setup.tmp"), true);
        fixture
    }
    fn process(&self, id: u32, image: PathBuf, same_session: bool) {
        self.processes.borrow_mut().retain(|entry| entry.id != id);
        self.processes.borrow_mut().push(Process { id, image, same_session });
    }
    fn attempt_dir(&self, name: &str) -> PathBuf {
        let path = self.running.join(name);
        fs::create_dir(&path).unwrap();
        path
    }
    fn update(&self, path: &Path) -> Attempt<Lease> {
        Attempt::for_update_with(self, path, "first", "1.2.3", &self.package, true).unwrap()
    }
    fn helper(
        &self, path: &Path, cli: &Path, parent: Option<u32>, engine: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        self.current.set(KEEPER);
        let args = [self.running.as_os_str().to_owned(), self.running.as_os_str().to_owned(),
            cli.as_os_str().to_owned(), INSTALLER.to_string().into(), path.as_os_str().to_owned()];
        run_installer_helper_with(self, args.into_iter().chain(parent.map(|pid| pid.to_string().into())), engine)
    }
}

impl MaintenanceSystem for Fixture {
    type Process = Process;
    type Gate = Lease;
    fn pid(&self) -> u32 { self.current.get() }
    fn session(&self) -> Result<&str, String> { Ok("isolated-session") }
    fn directory(&self) -> Result<PathBuf, String> { Ok(self.running.clone()) }
    fn registered_directory(&self) -> Result<Option<PathBuf>, String> { Ok(None) }
    fn gate(&self, root: &Path, retain: bool) -> Result<Lease, String> {
        assert_eq!(root, self.running);
        let count = self.gate.get();
        if (count != 0) != retain { return Err("维护锁不可用".into()); }
        self.gate.set(count + 1);
        Ok(Lease(self.gate.clone()))
    }
    fn exiting(&self) -> Result<bool, String> { Ok(self.gate.get() != 0) }
    fn open(&self, pid: u32) -> Result<Option<Process>, String> {
        Ok(self.processes.borrow().iter().find(|process| process.id == pid).cloned())
    }
    fn process_session(&self, process: &Process) -> Result<String, String> {
        Ok(if process.same_session { "isolated-session" } else { "different-session" }.into())
    }
    fn image(&self, process: &Process) -> Result<PathBuf, String> { Ok(process.image.clone()) }
    fn parent(&self, pid: u32) -> Result<u32, String> { assert_eq!(pid, KEEPER); Ok(self.parent.get()) }
    fn descends(&self, pid: u32, ancestor: u32) -> Result<bool, String> { Ok(pid == INSTALLER && ancestor == self.launcher.get()) }
    fn exited(&self, process: &Process, timeout: Duration) -> Result<bool, String> {
        match process.id {
            INSTALLER => self.installer_exit.borrow_mut().as_mut().expect("installer wait must be scripted")(timeout),
            KEEPER => Ok(self.keeper_exited.get()),
            HOST => { assert_eq!(timeout, Duration::from_secs(5)); Ok(self.host_exited.get()) }
            _ => panic!("cannot wait for another process"),
        }
    }
    fn terminate_idle_host(&self, pid: u32, original: &Process) -> Result<(), String> {
        assert_eq!(original.id, pid);
        self.terminated.set(Some(pid));
        if !self.allow_termination.get() { return Err("无法释放".into()); }
        self.host_exited.set(true);
        Ok(())
    }
    fn processes(&self, mut visit: impl FnMut(u32, &OsStr) -> Result<(), String>) -> Result<(), String> {
        for entry in self.processes.borrow().iter() {
            visit(entry.id, entry.image.file_name().unwrap())?;
        }
        // The snapshot can contain a process that exits before it can be opened.
        visit(80, OsStr::new(BACKGROUND_EXE))
    }
    fn cli_image(&self) -> Result<PathBuf, String> { Ok(self.cli.clone()) }
    fn now(&self) -> Instant { self.clock.get() }
    fn wait(&self, duration: Duration) {
        self.clock.set(self.now() + duration);
        if let Some(run) = self.on_wait.borrow_mut().take() { run(); }
    }
    fn idle_windows(&self, _: &Path, active: impl Fn() -> Result<(), String>, stop: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        if self.foreground_busy.get() { return Err("主窗口仍在转换".into()); }
        active()?;
        stop()?;
        active()
    }
    fn stop_host(&self, _: &Path, pid: u32, request: &str) -> Result<(), String> {
        self.host_requests.borrow_mut().push((pid, request.to_owned()));
        self.host_reply.borrow().clone().map_or(Ok(()), Err)
    }
    fn stop_modules(&self, gate: Lease, snapshot: impl FnOnce() -> Result<(), String>, engine: impl FnOnce() -> Result<(), String>) -> Result<Lease, String> {
        snapshot()?;
        engine()?;
        Ok(gate)
    }
}

fn recovery() -> RecoveryPlan {
    RecoveryPlan { resident: true, autostart: true, modules: vec![RecoveryModule::CodeAgent] }
}

#[test]
fn accepted_installer_holds_the_gate_until_its_own_release() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let other = fixture.attempt_dir("competing");
    let attempt = fixture.update(&path);
    assert_eq!(attempt.path(), path);
    let conflict = Attempt::for_update_with(&fixture, &other, "second", "1.2.4", &fixture.package, true);
    assert!(conflict.is_err() && !other.join(INTENT).exists());
    let delayed_receipt = path.clone();
    *fixture.on_wait.borrow_mut() = Some(Box::new(move || record_launcher(&delayed_receipt, LAUNCHER).unwrap()));
    fixture.process(KEEPER, fixture.running.join("JchTools-maintenance.exe"), true);
    let lease_count = fixture.gate.clone();
    let waited = Rc::new(Cell::new(0));
    let count = waited.clone();
    let receipt = path.clone();
    *fixture.installer_exit.borrow_mut() = Some(Box::new(move |timeout| {
        assert_eq!(lease_count.get(), 2, "接管前后不能打开启动窗口");
        if timeout.is_zero() {
            assert_eq!(accepted(&receipt)?, None);
            return Ok(false);
        }
        assert_eq!(accepted(&receipt)?, Some(INSTALLER));
        assert_eq!(fs::read(receipt.join("keeper")).unwrap(), b"22");
        assert!(!receipt.join("released").exists());
        let tick = count.get();
        count.set(tick + 1);
        fs::write(receipt.join("release"), if tick == 0 { b"99" } else { b"21" }).unwrap();
        Ok(false)
    }));
    fixture.helper(&path, &fixture.cli, Some(DESKTOP), || panic!("更新接管不重复停止")).unwrap();
    assert_eq!(waited.get(), 2, "其他尝试的释放不能结束本轮维护");
    assert_eq!(fs::read(path.join("released")).unwrap(), b"21");
    assert_eq!(fixture.gate.get(), 1);
    assert!(verify_acceptance(&fixture, &path, LAUNCHER).unwrap_err().contains("已释放"));
    attempt.decline().unwrap();
    assert_eq!(fs::read(path.join("parent-declined")).unwrap(), b"first");
    assert!(attempt.authorize_recovery().unwrap().is_none());
    assert_eq!(fixture.gate.get(), 0);
}

#[test]
fn acceptance_is_valid_only_while_the_original_keeper_is_alive() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    fixture.process(KEEPER, fixture.running.join("JchTools-maintenance.exe"), true);
    acknowledge_installer(&path, "first", INSTALLER, KEEPER).unwrap();
    assert_eq!(verify_acceptance(&fixture, &path, LAUNCHER), Ok(Some(INSTALLER)));
    assert!(verify_acceptance(&fixture, &path, 99).is_err());
    fixture.keeper_exited.set(true);
    assert!(verify_acceptance(&fixture, &path, LAUNCHER).is_err());
}

#[test]
fn manual_maintenance_refuses_a_running_owned_command_but_ignores_another_session() {
    let fixture = Fixture::new();
    let busy = fixture.attempt_dir("maintenance-21-001");
    fixture.process(CLI, fixture.cli.clone(), true);
    let err = fixture.helper(&busy, &fixture.cli, None, || panic!("有活动命令时不停止引擎")).unwrap_err();
    assert!(err.contains("jchocr 尚未退出"));
    assert_eq!(rejection(&busy), Ok(Some(err)));
    assert!(!busy.join(ACCEPTED).exists());
    assert_eq!(fixture.gate.get(), 0);

    let via_foreign = fixture.attempt_dir("maintenance-21-002");
    fixture.process(CLI, fixture.cli.clone(), false);
    let engine = Cell::new(false);
    let gates = fixture.gate.clone();
    *fixture.installer_exit.borrow_mut() = Some(Box::new(move |wait| {
        assert_eq!(gates.get(), 1);
        Ok(!wait.is_zero())
    }));
    fixture.helper(&via_foreign, &fixture.cli, None, || { engine.set(true); Ok(()) }).unwrap();
    assert!(engine.get());
    assert_eq!(accepted(&via_foreign), Ok(Some(INSTALLER)));
    assert_eq!(fs::read(via_foreign.join("released")).unwrap(), b"21");
    assert_eq!(fixture.gate.get(), 0);
}

#[test]
fn unverified_installer_stages_do_not_publish_acceptance() {
    for (failure, expected) in [
        ("missing launcher", "尚未确认被验证安装包的进程"),
        ("wrong ancestor", "安装器工作进程不属于"),
        ("wrong parent", "维护工具不是本次安装器的子进程"),
        ("installer exited", "交接前安装进程已经退出"),
        ("different cli", "命令入口不属于当前用户"),
        ("wrong desktop", "与已验证的更新交接不匹配"),
    ] {
        let fixture = Fixture::new();
        let path = fixture.attempt_dir("handoff-first");
        let attempt = fixture.update(&path);
        if failure != "missing launcher" { record_launcher(&path, LAUNCHER).unwrap(); }
        if failure == "wrong ancestor" { fixture.launcher.set(98); }
        if failure == "wrong parent" { fixture.parent.set(98); }
        *fixture.installer_exit.borrow_mut() = Some(Box::new(|duration| { assert!(duration.is_zero()); Ok(true) }));
        let cli = if failure == "different cli" { &fixture.package } else { &fixture.cli };
        let parent = if failure == "wrong desktop" { 98 } else { DESKTOP };
        let error = fixture.helper(&path, cli, Some(parent), || panic!("不能重复停止")).unwrap_err();
        assert!(error.contains(expected), "{failure}: {error}");
        assert_eq!(rejection(&path), Ok(Some(error)));
        assert_eq!(accepted(&path), Ok(None));
        assert_eq!(fixture.gate.get(), 1);
        drop(attempt);
        assert_eq!(fixture.gate.get(), 0);
    }
}

#[test]
fn default_logs_reconstruct_host_refusal_timeout_exit_and_single_use_recovery() {
    let logs = tempfile::tempdir().unwrap();
    crate::logging::with_isolated_default_log(logs.path(), exercise_host_stop_and_recovery).unwrap();
    let directory = logs.path().join(crate::logging::LOG_DIR);
    let info = fs::read_to_string(directory.join("info.log")).unwrap();
    let warn = fs::read_to_string(directory.join("warn.log")).unwrap();
    for (log, level, events) in [
        (&info, "[INFO]", &[
            ("maintenance_gate_acquired", "target"),
            ("maintenance_host_stop_requested", "peer_pid=30"),
            ("maintenance_host_stop_committed", "stop_host"),
            ("maintenance_host_exit_waiting", "timeout_ms=5000"),
            ("maintenance_host_exited", "peer_pid=30"),
            ("maintenance_recovery_authorized", "operation_id"),
            ("maintenance_recovery_consumed", "operation_id"),
        ][..]),
        (&warn, "[WARN]", &[
            ("maintenance_preflight_refused", "主窗口仍在转换"),
            ("maintenance_preflight_refused", "应答中断"),
            ("maintenance_host_reply_lost", "peer_pid=30"),
            ("maintenance_host_exit_timeout", "timeout_ms=5000"),
        ][..]),
    ] {
        let mut remaining = log.lines();
        for &(event, detail) in events {
            assert!(remaining.any(|line| line.contains(&format!("event={event}"))
                && line.contains(detail) && line.contains("operation_id=\"first\"")
                && line.contains("run_id=") && line.contains(level)),
                "默认日志缺少关联阶段 {event} ({detail}): {log}");
        }
    }
    assert_eq!(info.matches("event=maintenance_host_exited").count(), 1);
    assert_eq!(info.matches("event=maintenance_recovery_consumed").count(), 1);
}

#[test]
fn only_a_committed_idle_host_of_this_attempt_can_be_reaped() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let attempt = fixture.update(&path);
    fixture.allow_termination.set(true);
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    assert!(attempt.stop_idle_with(&fixture, || unreachable!()).is_err());
    assert_eq!(fixture.terminated.get(), None);
    mark(&path, "host-committed", b"first").unwrap();
    save(&path, PLAN, &StoppedHost { pid: HOST + 1, recovery: recovery() }).unwrap();
    assert!(attempt.stop_idle_with(&fixture, || unreachable!()).is_err());
    assert_eq!(fixture.terminated.get(), None);
    fs::remove_file(path.join(PLAN)).unwrap();
    save(&path, PLAN, &StoppedHost { pid: HOST, recovery: recovery() }).unwrap();
    attempt.stop_idle_with(&fixture, || unreachable!()).unwrap();
    assert_eq!(fixture.terminated.get(), Some(HOST));
    assert_eq!(fs::read(path.join("host-exited")).unwrap(), b"first");
}

fn exercise_host_stop_and_recovery() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let attempt = fixture.update(&path);
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    fixture.process(31, fixture.running.join("other").join(BACKGROUND_EXE), true);
    fixture.foreground_busy.set(true);
    assert!(attempt.stop_idle_with(&fixture, || unreachable!()).unwrap_err().contains("仍在转换"));
    assert!(fixture.host_requests.borrow().is_empty());
    fixture.foreground_busy.set(false);
    *fixture.host_reply.borrow_mut() = Some("应答中断".into());
    assert_eq!(attempt.stop_idle_with(&fixture, || unreachable!()), Err("应答中断".into()));

    fixture.current.set(HOST);
    let host = HostStop::verify_with(&fixture, &path).unwrap();
    let stopped = host.stop_with(&fixture, || Ok(recovery()), || {
        let plan: StoppedHost = read(&path, PLAN).unwrap();
        assert_eq!(plan.pid, HOST);
        assert!(!path.join("host-committed").exists());
        Ok(())
    }).unwrap();
    fixture.current.set(DESKTOP);
    assert!(attempt.stop_idle_with(&fixture, || unreachable!()).unwrap_err().contains("尚未确认退出"));
    assert!(!path.join("host-exited").exists());
    fixture.host_exited.set(true);
    drop(stopped);
    attempt.stop_idle_with(&fixture, || unreachable!()).unwrap();
    assert!(fixture.host_requests.borrow().iter().all(|(pid, uri)| *pid == HOST && uri.ends_with("handoff-first")));
    assert!(take_recovery_with(&fixture, &path).unwrap_err().contains("存在更新或退出决定"));
    assert_eq!(attempt.authorize_recovery().unwrap(), Some((path.clone(), true)));
    assert_eq!(take_recovery_with(&fixture, &path), Ok(recovery()));
    assert!(take_recovery_with(&fixture, &path).unwrap_err().contains("已使用"));
}

#[test]
fn cancellation_and_unknown_engine_terminal_do_not_commit_host_or_allow_recovery() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let attempt = fixture.update(&path);
    let host = HostStop::verify_with(&fixture, &path).unwrap();
    assert!(host.stop_with(&fixture, || Ok(recovery()), || Err("引擎终态未知".into())).is_err());
    assert!(!path.join("host-committed").exists());
    mark(&path, "release", b"21").unwrap();
    assert!(HostStop::verify_with(&fixture, &path).err().unwrap().contains("撤销"));
    assert!(attempt.stop_idle_with(&fixture, || panic!("撤销不再提交")).is_err());
    assert!(attempt.authorize_recovery().unwrap().is_none());
    assert_eq!(fixture.gate.get(), 0);
}

#[test]
fn authenticated_peers_require_actual_image_session_and_matching_legacy_copy() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-001");
    let image = path.join("JchTools-maintenance.exe");
    fs::copy(fixture.running.join(DESKTOP_EXE), &image).unwrap();
    fixture.current.set(KEEPER);
    fixture.process(KEEPER, image.clone(), true);
    let intent = Intent { id: "21-001".into(), target: None, owner: KEEPER,
        session: fixture.session().unwrap().into(), root: fixture.running.clone(), running: fixture.running.clone(),
        installer: None, accepts_background: false };
    let attempt = Attempt::begin(&fixture, path.clone(), intent).unwrap();
    assert_eq!(helper_process_with(&fixture, KEEPER).unwrap().id, KEEPER);
    assert!(verify_owner(&fixture, &path, &attempt.intent).is_ok());
    fs::write(&image, b"changed controller").unwrap();
    assert!(helper_process_with(&fixture, KEEPER).is_err());
    assert!(verify_owner(&fixture, &path, &attempt.intent).is_err());
    assert_eq!(foreground_at_with(&fixture, DESKTOP, &fixture.running).unwrap().unwrap().id, DESKTOP);
    assert!(foreground_at_with(&fixture, 95, &fixture.running).unwrap().is_none());
    fixture.process(DESKTOP, fixture.running.join(DESKTOP_EXE), false);
    assert!(foreground_at_with(&fixture, DESKTOP, &fixture.running).unwrap().is_none());
    fixture.process(HOST, fixture.running.join("foreign").join(BACKGROUND_EXE), true);
    assert!(background_at_with(&fixture, HOST, &fixture.running).err().unwrap().contains("不属于目标安装"));
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    assert_eq!(background_at_with(&fixture, HOST, &fixture.running).unwrap().id, HOST);
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), false);
    assert!(background_at_with(&fixture, HOST, &fixture.running).err().unwrap().contains("不属于当前用户会话"));
    fixture.process(HOST, fixture.running.join("snap-ocr-worker.exe"), true);
    assert!(attempt.stop_idle_with(&fixture, || panic!("旧后台不能绕过维护预检")).unwrap_err().contains("原版后台"));
}

#[test]
fn inaccessible_process_and_failed_wait_are_not_evidence_of_exit() {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, WAIT_FAILED};
    assert_eq!(process_open_result(Ok(12)), Ok(Some(12)));
    assert_eq!(
        process_open_result::<u32>(Err(io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER.cast_signed()))),
        Ok(None)
    );
    let denied = || io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.cast_signed());
    assert!(process_open_result::<u32>(Err(denied())).unwrap_err().contains("(os error 5)"));
    assert_eq!(process_wait_result(WAIT_OBJECT_0, || unreachable!()), Ok(true));
    assert_eq!(process_wait_result(WAIT_TIMEOUT, || unreachable!()), Ok(false));
    assert!(process_wait_result(WAIT_FAILED, denied).unwrap_err().contains("(os error 5)"));
}

#[test]
fn oversized_or_nonfile_receipts_never_grant_installer_ownership() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    fs::create_dir(path.join(ACCEPTED)).unwrap();
    assert!(verify_acceptance(&fixture, &path, LAUNCHER).unwrap_err().contains("凭据文件不安全"));
    fs::remove_dir(path.join(ACCEPTED)).unwrap();
    fs::write(path.join(ACCEPTED), [b'9'; 32_769]).unwrap();
    assert!(verify_acceptance(&fixture, &path, LAUNCHER).unwrap_err().contains("凭据文件不安全"));
    fs::write(path.join(ACCEPTED), b"21\n22").unwrap();
    assert!(verify_acceptance(&fixture, &path, LAUNCHER).unwrap_err().contains("回执无效"));
}

#[test]
fn helper_rejects_malformed_arguments_and_unrelated_installation() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-001");
    for (args, fragment) in [
        (vec![], "参数不完整"),
        (vec!["root", "running", "-", "0", "attempt"], "进程号无效"),
        (vec!["root", "running", "-", "21", "attempt", "10", "extra"], "参数无效"),
        (vec!["root", "running", "-", "21", "attempt"], "绝对目录"),
    ] {
        let error = run_installer_helper_with(&fixture, args.into_iter().map(OsString::from), || unreachable!()).unwrap_err();
        assert!(error.contains(fragment), "{error}");
    }
    let other = fixture.attempt_dir("another-installation");
    let arguments = [other.into_os_string(), fixture.running.as_os_str().to_owned(), "-".into(),
        "21".into(), path.as_os_str().to_owned()];
    let error = run_installer_helper_with(&fixture, arguments.into_iter(), || unreachable!()).unwrap_err();
    assert!(error.contains("安装根不匹配"));
    assert_eq!(rejection(&path), Ok(Some(error)));
    assert_eq!(accepted(&path), Ok(None));
}
