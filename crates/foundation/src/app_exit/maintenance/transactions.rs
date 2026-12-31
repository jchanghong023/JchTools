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
struct Process {
    id: u32,
    image: PathBuf,
    session: &'static str,
    started: u64,
    parent: u32,
    exited: Rc<Cell<bool>>,
}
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
    processes: Rc<RefCell<Vec<Process>>>,
    serial: Cell<u64>,
    registered: Cell<bool>,
    legacy_registered: Cell<bool>,
    inaccessible: Cell<Option<u32>>,
    gate: Rc<Cell<usize>>,
    parent: Cell<u32>,
    launcher: Cell<u32>,
    clock: Cell<Instant>,
    on_wait: RefCell<Option<Box<dyn FnOnce()>>>,
    installer_exit: RefCell<Option<Box<ExitObserver>>>,
    allow_termination: Cell<bool>,
    terminated: RefCell<Vec<u32>>,
    host_reply: RefCell<Option<String>>,
    host_requests: RefCell<Vec<(u32, String)>>,
    foreground_busy: Cell<bool>,
    foreground_requests: RefCell<Vec<u32>>,
    active: RefCell<Option<PathBuf>>,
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
            _temp: temp, running, cli, package, current: Cell::new(DESKTOP), processes: Rc::default(),
            serial: Cell::new(0), registered: Cell::new(true), legacy_registered: Cell::new(false),
            inaccessible: Cell::new(None), gate: Rc::new(Cell::new(0)), parent: Cell::new(INSTALLER), launcher: Cell::new(LAUNCHER),
            clock: Cell::new(Instant::now()), on_wait: RefCell::new(None), installer_exit: RefCell::new(None),
            host_reply: RefCell::new(None), allow_termination: Cell::new(false), terminated: RefCell::default(),
            host_requests: RefCell::new(Vec::new()), foreground_busy: Cell::new(false),
            foreground_requests: RefCell::new(Vec::new()),
            active: RefCell::new(None),
        };
        fixture.process(DESKTOP, fixture.running.join(DESKTOP_EXE), true);
        fixture.process(LAUNCHER, fixture.package.clone(), true);
        fixture.process(INSTALLER, fixture.running.join("Setup.tmp"), true);
        fixture
    }
    fn process(&self, id: u32, image: PathBuf, same_session: bool) {
        self.add_process(id, image, if same_session { "isolated-session" } else { "different-session" }, 0);
    }
    fn add_process(&self, id: u32, image: PathBuf, session: &'static str, parent: u32) {
        self.serial.set(self.serial.get() + 1);
        self.processes.borrow_mut().retain(|entry| entry.id != id);
        self.processes.borrow_mut().push(Process {
            id, image, session, parent, started: self.serial.get(), exited: Rc::default(),
        });
    }
    fn attempt_dir(&self, name: &str) -> PathBuf {
        let path = self.running.join(name);
        fs::create_dir(&path).unwrap();
        path
    }
    fn old_update(&self, path: &Path) -> Result<Attempt<Lease>, String> {
        // 磁盘凭据由已装旧版创建；本版本不再发起空闲交接。
        let intent = Intent {
            id: "first".into(), target: Some("1.2.3".into()), owner: DESKTOP, session: self.session()?.into(),
            root: self.running.clone(), running: self.running.clone(), installer: Some(self.package.clone()),
            accepts_background: true,
        };
        Attempt::begin(self, path.to_owned(), intent)
    }
    fn helper(
        &self, path: &Path, cli: &Path, parent: Option<u32>, engine: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        self.current.set(KEEPER);
        let args = [self.running.as_os_str().to_owned(), self.running.as_os_str().to_owned(),
            cli.as_os_str().to_owned(), INSTALLER.to_string().into(), path.as_os_str().to_owned()];
        run_installer_helper_with(self, args.into_iter().chain(parent.map(|pid| pid.to_string().into())), engine)
    }
    fn release_when_ready(&self, path: &Path, isolated: bool) {
        let path = path.to_owned();
        let gates = self.gate.clone();
        *self.installer_exit.borrow_mut() = Some(Box::new(move |timeout| {
            assert_ne!(gates.get(), 0, "停止和替换期间不能重新取得启动锁");
            if timeout.is_zero() { return Ok(false); }
            assert_eq!(accepted(&path)?, Some(INSTALLER));
            assert_eq!(path.join("isolated").exists(), isolated);
            mark(&path, "release", INSTALLER.to_string().as_bytes())?;
            Ok(false)
        }));
    }
    fn install(&self, path: &Path, parent: Option<u32>) -> Result<(), String> {
        let controller_directory = if parent.is_some() { &self.running } else { path };
        self.process(KEEPER, controller_directory.join("JchTools-maintenance.exe"), true);
        self.current.set(KEEPER);
        let args = [self.running.as_os_str().to_owned(), self.running.as_os_str().to_owned(),
            "-".into(), INSTALLER.to_string().into(), path.as_os_str().to_owned()];
        run_installer_helper_with(self, args.into_iter().chain(parent.map(|pid| pid.to_string().into())).chain(["install".into()]),
            || panic!("不能调用卸载的空闲引擎检查"))
    }
}

impl MaintenanceSystem for Fixture {
    type Process = Process;
    type Gate = Lease;
    fn pid(&self) -> u32 { self.current.get() }
    fn session(&self) -> Result<&str, String> { Ok("isolated-session") }
    fn directory(&self) -> Result<PathBuf, String> {
        Ok(self.active.borrow().clone().unwrap_or_else(|| self.running.clone()))
    }
    fn registered_directory(&self) -> Result<Option<PathBuf>, String> { Ok(self.registered.get().then(|| self.running.clone())) }
    fn registered_install_root(&self) -> Result<Option<PathBuf>, String> {
        Ok(self.legacy_registered.get().then(|| self.running.clone()))
    }
    fn gate(&self, root: &Path, retain: bool) -> Result<Lease, String> {
        assert_eq!(root, self.running);
        let count = self.gate.get();
        if (count != 0) != retain { return Err("维护锁不可用".into()); }
        self.gate.set(count + 1);
        Ok(Lease(self.gate.clone()))
    }
    fn exiting(&self) -> Result<bool, String> { Ok(self.gate.get() != 0) }
    fn open(&self, pid: u32) -> Result<Option<Process>, String> {
        if self.inaccessible.get() == Some(pid) { return Err("无法打开进程".into()); }
        Ok(self.processes.borrow().iter().find(|process| process.id == pid).cloned())
    }
    fn process_session(&self, process: &Process) -> Result<String, String> { Ok(process.session.into()) }
    fn birth(&self, process: &Process) -> Result<u64, String> { Ok(process.started) }
    fn image(&self, process: &Process) -> Result<PathBuf, String> { Ok(process.image.clone()) }
    fn parent(&self, pid: u32) -> Result<u32, String> {
        if pid == KEEPER { Ok(self.parent.get()) }
        else { self.open(pid)?.map(|process| process.parent).ok_or("不存在父进程".into()) }
    }
    fn descends(&self, pid: u32, ancestor: u32) -> Result<bool, String> { Ok(pid == INSTALLER && ancestor == self.launcher.get()) }
    fn exited(&self, process: &Process, timeout: Duration) -> Result<bool, String> {
        match process.id {
            INSTALLER => self.installer_exit.borrow_mut().as_mut().expect("installer wait must be scripted")(timeout),
            _ => Ok(process.exited.get()),
        }
    }
    fn terminate(&self, pid: u32, original: &Process) -> Result<(), String> {
        assert_eq!(original.id, pid);
        assert_eq!(self.open(pid)?.unwrap().started, original.started, "不能终止复用 PID 的新进程");
        self.terminated.borrow_mut().push(pid);
        if !self.allow_termination.get() { return Err("无法释放".into()); }
        original.exited.set(true);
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
    fn close_foreground(&self, _: &Path, pid: u32, original: &Process, _: Instant,
        active: &impl Fn() -> Result<(), String>) -> Result<(), String> {
        active()?;
        self.foreground_requests.borrow_mut().push(pid);
        if !self.foreground_busy.get() {
            original.exited.set(true);
        }
        Ok(())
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
    let attempt = fixture.old_update(&path).unwrap();
    let conflict = fixture.old_update(&other);
    assert!(conflict.is_err() && !other.join(INTENT).exists());
    let delayed_receipt = path.clone();
    *fixture.on_wait.borrow_mut() = Some(Box::new(move || save(&delayed_receipt, "launcher.json", &LAUNCHER).unwrap()));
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
    fixture.install(&path, Some(DESKTOP)).unwrap();
    assert_eq!(waited.get(), 2, "其他尝试的释放不能结束本轮维护");
    assert_eq!(fs::read(path.join("released")).unwrap(), b"21");
    assert_eq!(fixture.gate.get(), 1);
    assert!(recovery_candidate(&path, &attempt.intent).unwrap().is_none());
    drop(attempt);
    assert_eq!(fixture.gate.get(), 0);
}

#[test]
fn manual_maintenance_refuses_a_running_owned_command_but_ignores_another_session() {
    let fixture = Fixture::new();
    let busy = fixture.attempt_dir("maintenance-21-001");
    fixture.process(CLI, fixture.cli.clone(), true);
    let err = fixture.helper(&busy, &fixture.cli, None, || panic!("有活动命令时不停止引擎")).unwrap_err();
    assert!(err.contains("jchocr 尚未退出"));
    assert_eq!(fs::read_to_string(busy.join("rejected")).unwrap(), err);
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
        let attempt = fixture.old_update(&path).unwrap();
        if failure != "missing launcher" { save(&path, "launcher.json", &LAUNCHER).unwrap(); }
        if failure == "wrong ancestor" { fixture.launcher.set(98); }
        if failure == "wrong parent" { fixture.parent.set(98); }
        *fixture.installer_exit.borrow_mut() = Some(Box::new(|duration| { assert!(duration.is_zero()); Ok(true) }));
        let cli = if failure == "different cli" { &fixture.package } else { &fixture.cli };
        let parent = if failure == "wrong desktop" { 98 } else { DESKTOP };
        let error = fixture.helper(&path, cli, Some(parent), || panic!("不能重复停止")).unwrap_err();
        assert!(error.contains(expected), "{failure}: {error}");
        assert_eq!(fs::read_to_string(path.join("rejected")).unwrap(), error);
        assert_eq!(accepted(&path), Ok(None));
        assert_eq!(fixture.gate.get(), 1);
        drop(attempt);
        assert_eq!(fixture.gate.get(), 0);
    }
}

#[test]
fn uninstall_preserves_old_rollback_but_rejects_an_unfinished_active_deployment() {
    let fixture = Fixture::new();
    let rollback = fixture.attempt_dir(".jchtools-install-rollback").join("unfinished");
    fs::write(&rollback, b"previous").unwrap();
    let running = fixture.attempt_dir("JchTools-update-456");
    fs::write(running.join("update-installed"), b"").unwrap();
    let pending = fixture.attempt_dir("JchTools-deployment-123").join("unfinished");
    fixture.current.set(KEEPER);
    let uninstall = |dir: &Path, name: &str, allowed: bool| {
        let path = fixture.attempt_dir(name);
        fixture.release_when_ready(&path, false);
        let args = [fixture.running.clone().into_os_string(), dir.as_os_str().to_owned(),
            "-".into(), INSTALLER.to_string().into(), path.clone().into_os_string()];
        let result = run_installer_helper_with(&fixture, args.into_iter(), || Ok(()));
        if allowed {
            result.unwrap();
            assert_eq!(accepted(&path), Ok(Some(INSTALLER)));
        } else {
            assert!(result.unwrap_err().contains("未完成"));
            assert_eq!(accepted(&path), Ok(None));
        }
        assert_eq!(fixture.gate.get(), 0);
    };
    uninstall(&fixture.running, "maintenance-21-101", false);
    fs::write(&pending, b"JchTools-update-456").unwrap();
    uninstall(&running, "maintenance-21-102", false);
    fs::write(&pending, b".").unwrap();
    uninstall(&running, "maintenance-21-103", true);
    assert_eq!(fs::read(rollback).unwrap(), b"previous");
    assert_eq!(fs::read(pending).unwrap(), b".");
}

#[test]
fn uninstall_does_not_terminate_a_background_without_a_safe_exit() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-003");
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    fixture.allow_termination.set(true);
    let error = fixture.helper(&path, &fixture.cli, None, || panic!("必须等待原后台")).unwrap_err();
    assert!(error.contains("尚未确认退出"));
    assert!(fixture.terminated.borrow().is_empty());
    assert!(!path.join("host-exited").exists());
}

#[test]
fn legacy_recovery_requires_the_same_initiator_and_a_single_confirmed_exit() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let attempt = fixture.old_update(&path).unwrap();
    fixture.current.set(HOST);
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    let host = HostStop::verify_with(&fixture, &path).unwrap();
    let gate = host.stop_with(&fixture, || Ok(recovery()), || Ok(())).unwrap();
    assert_eq!(fs::read(path.join("host-committed")).unwrap(), b"first");
    assert_eq!(read::<StoppedHost>(&path, PLAN).unwrap().pid, HOST);
    assert!(take_recovery_with(&fixture, &path).unwrap_err().contains("退出决定"));
    drop(gate);
    drop(attempt);
    assert!(take_recovery_with(&fixture, &path).unwrap_err().contains("不存在允许恢复"));
    mark(&path, "host-exited", b"other").unwrap();
    assert!(take_recovery_with(&fixture, &path).unwrap_err().contains("退出回执"));
    fs::write(path.join("host-exited"), b"first").unwrap();
    mark(&path, RECOVER, b"different").unwrap();
    assert!(take_recovery_with(&fixture, &path).unwrap_err().contains("凭据不匹配"));
    fs::write(path.join(RECOVER), b"first").unwrap();
    fixture.process(DESKTOP, fixture.running.join("other.exe"), true);
    assert!(take_recovery_with(&fixture, &path).unwrap_err().contains("前台已经变更"));
    fixture.process(DESKTOP, fixture.running.join(DESKTOP_EXE), true);
    assert_eq!(take_recovery_with(&fixture, &path), Ok(recovery()));
    assert!(take_recovery_with(&fixture, &path).unwrap_err().contains("已使用"));
}

#[test]
fn legacy_lost_stop_reply_requires_both_commit_and_actual_exit() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let attempt = fixture.old_update(&path).unwrap();
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    *fixture.host_reply.borrow_mut() = Some("管道断开".into());
    let stop = || attempt.stop_idle_with(&fixture, || panic!("仍有后台，不能当作无宿主"));
    assert_eq!(stop(), Err("管道断开".into()));
    mark(&path, "host-committed", b"first").unwrap();
    assert!(stop().unwrap_err().contains("尚未确认退出"));
    assert!(!path.join("host-exited").exists());
    fixture.open(HOST).unwrap().unwrap().exited.set(true);
    stop().unwrap();
    assert_eq!(fs::read(path.join("host-exited")).unwrap(), b"first");
    assert!(fixture.terminated.borrow().is_empty());
}

#[test]
fn numbered_registration_and_previous_host_must_belong_to_the_selected_installation() {
    let fixture = Fixture::new();
    let active = fixture.attempt_dir("秒启工具箱-update-81");
    let unrelated = fixture.attempt_dir("elsewhere");
    assert_eq!(gate_root_with(&active, || Ok(Some(active.clone()))), Ok(fixture.running.as_path()));
    assert_eq!(gate_root_with(&active, || Ok(Some(unrelated.clone()))), Ok(active.as_path()));
    assert!(install::verify_registration(&fixture, &fixture.running, &unrelated).is_err());
    fs::write(active.join(install::PREVIOUS), "relative").unwrap();
    assert!(install::require_previous_exited(&fixture, &active).is_err());
    fs::write(active.join(install::PREVIOUS), fixture.running.to_str().unwrap()).unwrap();
    fixture.process(DESKTOP, active.join(DESKTOP_EXE), true);
    fixture.process(86, fixture.running.join("xberg/xberg.exe"), true);
    assert!(install::require_previous_exited(&fixture, &active).unwrap_err().contains("第二个后台"));
    assert!(active.join(install::PREVIOUS).exists());
    fixture.open(86).unwrap().unwrap().exited.set(true);
    install::require_previous_exited(&fixture, &active).unwrap();
    assert!(!active.join(install::PREVIOUS).exists());
}

#[test]
fn cancellation_and_unknown_engine_terminal_do_not_commit_host_or_allow_recovery() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let attempt = fixture.old_update(&path).unwrap();
    let host = HostStop::verify_with(&fixture, &path).unwrap();
    assert!(host.stop_with(&fixture, || Ok(recovery()), || Err("引擎终态未知".into())).is_err());
    assert!(!path.join("host-committed").exists());
    mark(&path, "release", b"21").unwrap();
    assert!(HostStop::verify_with(&fixture, &path).err().unwrap().contains("撤销"));
    assert!(attempt.stop_idle_with(&fixture, || panic!("撤销不再提交")).is_err());
    assert!(recovery_candidate(&path, &attempt.intent).unwrap().is_none());
    drop(attempt);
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
fn confirmed_install_reaps_unresponsive_old_window_backgrounds_and_engines() {
    const LEGACY: u32 = 31;
    const ENGINE: u32 = 32;
    const LEGACY_ENGINE: u32 = 33;
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-004");
    fixture.registered.set(false);
    fixture.legacy_registered.set(true);
    fixture.foreground_busy.set(true);
    fixture.process(CLI, fixture.cli.clone(), true);
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    fixture.process(LEGACY, fixture.running.join("snap-ocr-worker.exe"), true);
    fixture.add_process(ENGINE, fixture.running.join("xberg/xberg.exe"), "isolated-session", HOST);
    fixture.add_process(LEGACY_ENGINE, fixture.running.join("user-assets/xberg.exe"), "isolated-session", LEGACY);
    *fixture.host_reply.borrow_mut() = Some("后台忙碌或控制管道无响应".into());
    fixture.allow_termination.set(true);
    fixture.release_when_ready(&path, false);
    let started = fixture.now();
    let state = tempfile::tempdir().unwrap();
    crate::logging::with_isolated_default_log(state.path(), || fixture.install(&path, None)).unwrap().unwrap();
    let warnings = fs::read_to_string(state.path().join("logs/warn.log")).unwrap();
    let info = fs::read_to_string(state.path().join("logs/info.log")).unwrap();
    assert!(warnings.contains("maintenance_install_terminate") && warnings.contains(BACKGROUND_EXE));
    assert!(info.contains("maintenance_installer_released") && info.contains("21-004"));

    assert_eq!(fixture.now() - started, Duration::from_secs(3));
    assert_eq!(&*fixture.foreground_requests.borrow(), &[DESKTOP]);
    assert_eq!(&*fixture.terminated.borrow(), &[DESKTOP, HOST, LEGACY, ENGINE, LEGACY_ENGINE]);
    assert!(fixture.host_requests.borrow().is_empty(), "不要求旧后台实现新版维护协议");
    assert!(!fixture.open(CLI).unwrap().unwrap().exited.get());
    assert!(fixture.open(DESKTOP).unwrap().unwrap().exited.get(), "确认安装后旧主窗口必须退出");
    assert!(!path.join("host-committed").exists());
    assert_eq!(fixture.gate.get(), 0);
    assert_eq!(fs::read(path.join("released")).unwrap(), b"21");
}

#[test]
fn install_lets_the_old_window_close_without_force_and_leaves_other_windows_alone() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-016");
    fixture.process(11, fixture.running.join("other").join(DESKTOP_EXE), true);
    fixture.process(12, fixture.running.join(DESKTOP_EXE), false);
    fixture.release_when_ready(&path, true);
    fixture.install(&path, None).unwrap();

    assert_eq!(&*fixture.foreground_requests.borrow(), &[DESKTOP]);
    assert!(fixture.open(DESKTOP).unwrap().unwrap().exited.get());
    for pid in [11, 12] {
        assert!(!fixture.open(pid).unwrap().unwrap().exited.get());
    }
    assert!(fixture.terminated.borrow().is_empty());
}

#[test]
fn unresponsive_old_window_that_cannot_be_ended_does_not_block_isolated_install() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-017");
    fixture.foreground_busy.set(true);
    fixture.release_when_ready(&path, true);
    let started = fixture.now();
    fixture.install(&path, None).unwrap();

    assert_eq!(fixture.now() - started, Duration::from_secs(5));
    assert_eq!(&*fixture.foreground_requests.borrow(), &[DESKTOP]);
    assert_eq!(&*fixture.terminated.borrow(), &[DESKTOP]);
    assert!(!fixture.open(DESKTOP).unwrap().unwrap().exited.get());
    assert!(path.join("isolated").exists());
    assert!(!path.join("rejected").exists());
}

#[test]
fn old_window_releases_during_grace_without_ending_a_reused_pid() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-018");
    fixture.foreground_busy.set(true);
    fixture.allow_termination.set(true);
    fixture.release_when_ready(&path, true);
    let original = fixture.open(DESKTOP).unwrap().unwrap();
    let processes = Rc::clone(&fixture.processes);
    *fixture.on_wait.borrow_mut() = Some(Box::new(move || {
        original.exited.set(true);
        let mut replacement = original;
        replacement.started += 10;
        replacement.exited = Rc::default();
        processes.borrow_mut().retain(|process| process.id != DESKTOP);
        processes.borrow_mut().push(replacement);
    }));
    fixture.install(&path, None).unwrap();

    assert!(fixture.terminated.borrow().is_empty());
    assert!(!fixture.open(DESKTOP).unwrap().unwrap().exited.get());
    assert!(path.join("isolated").exists());
}

#[test]
fn only_the_live_install_lease_can_authorize_the_new_controller_to_close_the_window() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-019");
    let controller = path.join("JchTools-maintenance.exe");
    fixture.process(KEEPER, controller, true);
    let window = fixture.running.clone();
    let attempt = Attempt::begin(&fixture, path.clone(), Intent {
        id: "21-019".into(), target: None, owner: KEEPER, session: fixture.session().unwrap().into(),
        root: window.clone(), running: window, installer: None, accepts_background: false,
    }).unwrap();
    *fixture.installer_exit.borrow_mut() = Some(Box::new(|_| Ok(false)));
    assert!(installer_foreground_helper_with(&fixture, KEEPER).is_err());

    let installer = fixture.open(INSTALLER).unwrap().unwrap();
    save(&path, INSTALL_FOREGROUND, &ForegroundClose {
        installer: INSTALLER, started: installer.started,
    }).unwrap();
    assert_eq!(installer_foreground_helper_with(&fixture, KEEPER).unwrap().id, KEEPER);
    fixture.process(INSTALLER, installer.image, true);
    assert!(installer_foreground_helper_with(&fixture, KEEPER).is_err());
    drop(attempt);
    assert!(installer_foreground_helper_with(&fixture, KEEPER).is_err());
}

#[test]
fn lease_survives_a_bounded_termination_failure_until_installer_release() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-005");
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    fixture.release_when_ready(&path, true);
    let started = fixture.now();
    fixture.install(&path, None).unwrap();
    assert_eq!(fixture.now() - started, Duration::from_secs(2));
    assert_eq!(&*fixture.terminated.borrow(), &[HOST]);
    assert!(!fixture.open(HOST).unwrap().unwrap().exited.get());
    assert!(!path.join("rejected").exists());
    assert_eq!(fixture.gate.get(), 0);
}

#[test]
fn exit_between_snapshot_and_termination_never_kills_a_reused_pid() {
    for reused in [false, true] {
        let fixture = Fixture::new();
        fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
        let original = fixture.open(HOST).unwrap().unwrap();
        let stopped = install::stop(&fixture, &fixture.running, &fixture.running, || {
            original.exited.set(true);
            if reused { fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true); }
            Ok(())
        }, || Ok(()));
        assert_eq!(stopped.is_err(), reused);
        assert!(fixture.terminated.borrow().is_empty());
        assert_eq!(fixture.open(HOST).unwrap().unwrap().exited.get(), !reused);
    }
}

#[test]
fn unregistered_old_release_with_paired_binaries_is_stopped_without_an_ipc_handshake() {
    for name in ["snap-ocr-worker.exe", BACKGROUND_EXE] {
        let fixture = Fixture::new();
        let path = fixture.attempt_dir("maintenance-21-006");
        fixture.registered.set(false);
        let host = fixture.running.join(name);
        fs::write(&host, b"old release").unwrap();
        fixture.process(HOST, host, true);
        fixture.process(31, fixture.running.join("other").join(name), true);
        fixture.allow_termination.set(true);
        fixture.release_when_ready(&path, false);
        fixture.install(&path, None).unwrap();
        assert_eq!(&*fixture.terminated.borrow(), &[HOST]);
        assert!(fixture.host_requests.borrow().is_empty());
        assert!(!fixture.open(31).unwrap().unwrap().exited.get());
        assert_eq!(accepted(&path), Ok(Some(INSTALLER)));
    }
}

#[test]
fn foreign_unverified_and_orphaned_processes_are_never_terminated() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-007");
    for (pid, image, session, parent) in [
        (41, "foreign/JchTools.Background.exe", "isolated-session", 0),
        (42, BACKGROUND_EXE, "different-session", 0),
        (43, "snap-ocr-worker.exe", "different-user", 0),
        (44, "foreign/xberg.exe", "isolated-session", 41),
        (45, BACKGROUND_EXE, "isolated-session", 0),
        (46, "xberg/xberg.exe", "isolated-session", 49),
        (47, "windowsapps/jchocr.exe", "isolated-session", 0),
        (HOST, BACKGROUND_EXE, "isolated-session", 0),
    ] {
        fixture.add_process(pid, fixture.running.join(image), session, parent);
    }
    fixture.inaccessible.set(Some(45));
    fixture.allow_termination.set(true);
    fixture.release_when_ready(&path, true);
    fixture.install(&path, None).unwrap();
    assert_eq!(&*fixture.terminated.borrow(), &[HOST]);
}

#[test]
fn old_intent_authentication_failure_does_not_inherit_the_gate_and_manual_retry_revalidates_registration() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let old = fixture.old_update(&path).unwrap();
    save(&path, "launcher.json", &LAUNCHER).unwrap();
    fixture.launcher.set(99);
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    assert!(fixture.install(&path, Some(DESKTOP)).unwrap_err().contains("安装器工作进程不属于"));
    assert!(fixture.terminated.borrow().is_empty());
    assert_eq!(fixture.gate.get(), 1);
    drop(old);

    let unregistered = fixture.attempt_dir("maintenance-21-008");
    fixture.registered.set(false);
    assert!(fixture.install(&unregistered, None).unwrap_err().contains("已登记"));
    assert!(fixture.terminated.borrow().is_empty());

    let fresh = fixture.attempt_dir("maintenance-21-009");
    fixture.registered.set(true);
    fixture.allow_termination.set(true);
    fixture.release_when_ready(&fresh, false);
    fixture.install(&fresh, None).unwrap();
    assert_eq!(&*fixture.terminated.borrow(), &[HOST]);
    assert_eq!(fixture.gate.get(), 0);
}

#[test]
fn opening_after_reinstall_consumes_only_a_released_previous_runtime() {
    let fixture = Fixture::new();
    let prior = fixture.attempt_dir("old-release");
    let marker = fixture.running.join(install::PREVIOUS);
    fs::write(&marker, prior.to_str().unwrap()).unwrap();
    let rollback = fixture.attempt_dir(".jchtools-install-rollback");
    fs::write(rollback.join("unfinished"), "previous").unwrap();
    assert!(require_install_ready_with(&fixture).unwrap_err().contains("未完成"));
    assert!(marker.exists());
    fs::remove_file(rollback.join("unfinished")).unwrap();
    let deployment = fixture.attempt_dir("JchTools-deployment-123");
    fs::write(deployment.join("unfinished"), b"").unwrap();
    assert!(require_install_ready_with(&fixture).unwrap_err().contains("未完成"));
    fs::remove_file(deployment.join("unfinished")).unwrap();
    fixture.process(HOST, prior.join(BACKGROUND_EXE), true);
    assert!(require_install_ready_with(&fixture).unwrap_err().contains("第二个后台"));
    fixture.open(HOST).unwrap().unwrap().exited.set(true);
    require_install_ready_with(&fixture).unwrap();
    assert!(!marker.exists());
    assert!(fixture.terminated.borrow().is_empty());
}

#[test]
fn numbered_install_with_only_uninstall_root_registration_is_owned() {
    let fixture = Fixture::new();
    let numbered = fixture.running.join("JchTools-update-55");
    fs::create_dir(&numbered).unwrap();
    fs::write(numbered.join(DESKTOP_EXE), b"app").unwrap();
    fs::write(numbered.join(BACKGROUND_EXE), b"background").unwrap();
    fixture.registered.set(false);
    fixture.legacy_registered.set(true);
    *fixture.active.borrow_mut() = Some(numbered.clone());
    assert!(install::verify_registration(&fixture, &fixture.running, &numbered).is_ok());
    fixture.legacy_registered.set(false);
    assert!(install::verify_registration(&fixture, &fixture.running, &numbered).is_ok());
    fs::remove_file(numbered.join(DESKTOP_EXE)).unwrap();
    assert!(install::verify_registration(&fixture, &fixture.running, &numbered).is_err());
}

#[test]
fn numbered_install_ignores_root_legacy_journal_and_reads_root_runtime_marker() {
    let fixture = Fixture::new();
    let numbered = fixture.running.join("秒启工具箱-update-77");
    fs::create_dir(&numbered).unwrap();
    fs::write(numbered.join("update-installed"), b"").unwrap();
    *fixture.active.borrow_mut() = Some(numbered.clone());
    let rollback = fixture.running.join(".jchtools-install-rollback");
    fs::create_dir_all(&rollback).unwrap();
    fs::write(rollback.join("unfinished"), b"previous").unwrap();
    let prior = fixture.attempt_dir("old-release-2");
    let marker = fixture.running.join(install::PREVIOUS);
    fs::write(&marker, prior.to_str().unwrap()).unwrap();
    fixture.process(HOST, prior.join(BACKGROUND_EXE), true);
    assert!(require_install_ready_with(&fixture).unwrap_err().contains("第二个后台"));
    // 再次换位时，上一编号版的前序记录仍可能只在根目录。
    let next = fixture.attempt_dir("秒启工具箱-update-78");
    fs::write(next.join(install::PREVIOUS), numbered.to_str().unwrap()).unwrap();
    assert!(install::require_previous_exited(&fixture, &next).unwrap_err().contains("第二个后台"));
    fixture.open(HOST).unwrap().unwrap().exited.set(true);
    install::require_previous_exited(&fixture, &next).unwrap();
    require_install_ready_with(&fixture).unwrap();
    assert!(!marker.exists());
    assert!(rollback.join("unfinished").exists());
}

#[test]
fn interrupted_numbered_deployment_blocks_only_its_target() {
    let fixture = Fixture::new();
    let pending = fixture.attempt_dir("JchTools-deployment-201").join("unfinished");
    let incomplete = fixture.attempt_dir("JchTools-update-200");
    let complete = fixture.attempt_dir("JchTools-update-202");
    for dir in [&incomplete, &complete] {
        fs::write(dir.join("update-installed"), b"").unwrap();
    }
    *fixture.active.borrow_mut() = Some(incomplete.clone());
    fs::write(&pending, incomplete.file_name().unwrap().to_str().unwrap()).unwrap();
    assert!(require_install_ready_with(&fixture).unwrap_err().contains("未完成"));
    *fixture.active.borrow_mut() = Some(complete.clone());
    assert!(require_install_ready_with(&fixture).is_ok());
    fs::write(&pending, b"").unwrap();
    assert!(require_install_ready_with(&fixture).unwrap_err().contains("未完成"));
    fs::write(complete.join(".jchtools-deployment-isolated"), b"JchTools-deployment-201\n").unwrap();
    assert!(require_install_ready_with(&fixture).is_ok());
}

#[test]
fn confirmed_install_holds_the_launch_gate_after_cancelled_tray_exit() {
    let fixture = Fixture::new();
    let tray = fixture.gate(&fixture.running, false).unwrap();
    let path = fixture.attempt_dir("maintenance-21-033");
    *fixture.on_wait.borrow_mut() = Some(Box::new(move || drop(tray)));
    fixture.foreground_busy.set(true);
    fixture.release_when_ready(&path, true);
    fixture.install(&path, None).unwrap();
    assert_eq!(accepted(&path), Ok(Some(INSTALLER)));
    assert_eq!(fixture.gate.get(), 0);
}

#[test]
fn old_engine_pid_parent_reuse_and_invalid_install_controller_do_not_grant_termination() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("maintenance-21-014");
    fixture.add_process(91, fixture.running.join("xberg/xberg.exe"), "isolated-session", HOST);
    fixture.process(HOST, fixture.running.join(BACKGROUND_EXE), true);
    fixture.allow_termination.set(true);
    fixture.release_when_ready(&path, true);
    fixture.install(&path, None).unwrap();
    assert_eq!(&*fixture.terminated.borrow(), &[HOST]);
    assert!(!fixture.open(91).unwrap().unwrap().exited.get());
    let next = fixture.attempt_dir("maintenance-21-015");
    fixture.process(KEEPER, fixture.running.join("untrusted.exe"), true);
    let args = [fixture.running.as_os_str().to_owned(), fixture.running.as_os_str().to_owned(),
        "-".into(), INSTALLER.to_string().into(), next.as_os_str().to_owned(), "install".into()];
    let error = run_installer_helper_with(&fixture, args.into_iter(), || unreachable!()).unwrap_err();
    assert!(error.contains("维护工具的归属"));
    assert_eq!(accepted(&next), Ok(None));
}

#[test]
fn switched_background_cannot_start_until_the_inherited_previous_runtime_releases() {
    let fixture = Fixture::new();
    let previous = fixture.attempt_dir("old-root");
    let intermediate = fixture.attempt_dir("previous-switch");
    let next = fixture.attempt_dir("new-root");
    let marker = install::PREVIOUS;
    fs::write(intermediate.join(marker), previous.to_str().unwrap()).unwrap();
    fs::write(next.join(marker), format!("{}\r\n", intermediate.display())).unwrap();
    fixture.process(HOST, previous.join(DESKTOP_EXE), true);
    fixture.process(HOST + 1, previous.join(BACKGROUND_EXE), false);
    assert!(install::require_previous_exited(&fixture, &next).unwrap_err().contains("未启动第二个"));
    assert!(next.join(marker).exists());
    assert!(fixture.terminated.borrow().is_empty());

    fixture.open(HOST).unwrap().unwrap().exited.set(true);
    install::require_previous_exited(&fixture, &next).unwrap();
    assert!(!next.join(marker).exists());

    let removed = fixture.running.join("already-removed");
    fs::write(next.join(marker), removed.to_str().unwrap()).unwrap();
    install::require_previous_exited(&fixture, &next).unwrap();
    assert!(!next.join(marker).exists());
}

#[test]
fn reinstall_suppresses_launch_while_a_preceding_foreground_still_exists() {
    let fixture = Fixture::new();
    let previous = fixture.attempt_dir("previous-install-root");
    fs::write(fixture.running.join(install::PREVIOUS), previous.to_str().unwrap()).unwrap();
    fixture.process(HOST, previous.join(DESKTOP_EXE), true);
    fixture.allow_termination.set(true);
    let path = fixture.attempt_dir("maintenance-21-034");
    fixture.release_when_ready(&path, true);
    fixture.install(&path, None).unwrap();
    assert!(!fixture.terminated.borrow().contains(&HOST));
    fixture.open(HOST).unwrap().unwrap().exited.set(true);
    let path = fixture.attempt_dir("maintenance-21-035");
    fixture.release_when_ready(&path, false);
    fixture.install(&path, None).unwrap();
}

#[test]
fn interrupted_legacy_authorization_cannot_replay_work_or_accept_a_substituted_parent() {
    let fixture = Fixture::new();
    let path = fixture.attempt_dir("handoff-first");
    let _attempt = fixture.old_update(&path).unwrap();
    let host = HostStop::verify_with(&fixture, &path).unwrap();
    let result = host.stop_with(&fixture, || Err("无法保存恢复计划".into()), || panic!("不得开始停机"));
    assert!(result.err().unwrap().contains("无法保存恢复计划"));
    assert!(!path.join(PLAN).exists());
    assert!(!path.join("host-committed").exists());
    save(&path, "launcher.json", &LAUNCHER).unwrap();
    fixture.process(LAUNCHER, fixture.running.join("untrusted.exe"), true);
    assert!(fixture.install(&path, Some(DESKTOP)).unwrap_err().contains("不属于已验证"));
    assert!(!path.join(ACCEPTED).exists());
    assert!(fixture.terminated.borrow().is_empty());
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
    assert_eq!(fs::read_to_string(path.join("rejected")).unwrap(), error);
    assert_eq!(accepted(&path), Ok(None));
}
