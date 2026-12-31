//! 离线退出协调：进程、管道和时钟均由内存夹具提供。
#![allow(clippy::unwrap_used)]

use super::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

struct TestState {
    _serial: MutexGuard<'static, ()>,
    was_hosting: bool,
}

impl TestState {
    fn begin() -> Self {
        let serial = crate::test_support::env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self {
            _serial: serial,
            was_hosting: crate::app_exit::hosting_modules(),
        }
    }
}

impl Drop for TestState {
    fn drop(&mut self) {
        drop(RETRY_GUARD.lock().unwrap().take());
        super::super::HOSTING_MODULES.store(self.was_hosting, Ordering::Release);
        PAUSED.cancel(0);
        STOPPING.store(false, Ordering::Release);
    }
}

struct ManualClock<'a> {
    now: Cell<Instant>,
    on_sleep: &'a dyn Fn(),
}

impl<'a> ManualClock<'a> {
    fn new(on_sleep: &'a dyn Fn()) -> Self {
        Self {
            now: Cell::new(Instant::now()),
            on_sleep,
        }
    }
}

impl Clock for ManualClock<'_> {
    fn now(&self) -> Instant {
        self.now.get()
    }

    fn sleep(&self, duration: Duration) {
        self.now.set(self.now() + duration);
        (self.on_sleep)();
    }
}

#[derive(Clone, Copy)]
enum Opening {
    Ready,
    BusyOnce,
    Busy,
    Missing,
}

#[derive(Clone, Copy)]
enum ExitAt {
    Never,
    Already,
    Connecting,
    AfterStop(Duration),
}

struct Script {
    pid: u32,
    file: &'static str,
    verified: bool,
    server: Option<u32>,
    opening: Cell<Opening>,
    preflight: Result<&'static [u8], io::ErrorKind>,
    ack: Result<&'static [u8], io::ErrorKind>,
    refreshed: Option<&'static [u8]>,
    later_refresh: Option<&'static [u8]>,
    rechecks: Cell<usize>,
    parent_pid: u32,
    identity_error: Option<&'static str>,
    exit_at: ExitAt,
    sent: Cell<Option<u8>>,
    opened_at: Cell<Option<Instant>>,
}

impl Script {
    fn new(pid: u32, preflight: &'static [u8]) -> Self {
        Self {
            pid,
            file: "JchTools.exe",
            verified: true,
            server: Some(pid),
            opening: Cell::new(Opening::Ready),
            preflight: Ok(preflight),
            ack: Ok(b"S\n"),
            refreshed: None,
            later_refresh: None,
            rechecks: Cell::new(0),
            parent_pid: 0,
            identity_error: None,
            exit_at: ExitAt::Never,
            sent: Cell::new(None),
            opened_at: Cell::new(None),
        }
    }
}

struct MemoryPipe {
    script: Rc<Script>,
    offset: usize,
}

impl MemoryPipe {
    fn remaining(&self) -> io::Result<&[u8]> {
        let bytes = match self.script.sent.get() {
            Some(b'R') => {
                let refreshed = if self.script.rechecks.get() > 1 {
                    self.script.later_refresh.or(self.script.refreshed)
                } else {
                    self.script.refreshed
                };
                refreshed.map(Ok).unwrap_or(self.script.preflight)
            }
            Some(_) => self.script.ack,
            None => self.script.preflight,
        };
        Ok(&bytes.map_err(io::Error::from)?[self.offset..])
    }
}

impl Read for MemoryPipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.remaining()?.read(buffer)?;
        self.offset += count;
        Ok(count)
    }
}

impl Write for MemoryPipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() == 1 && bytes[0] == b'R' {
            self.script.rechecks.set(self.script.rechecks.get() + 1);
        }
        let [decision] = bytes else {
            panic!("无效的退出指令：{bytes:?}");
        };
        self.script.sent.set(Some(*decision));
        self.offset = 0;
        Ok(1)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ExitPipe for MemoryPipe {
    fn server_pid(&self) -> io::Result<u32> {
        self.script
            .server
            .ok_or_else(|| io::Error::other("server unavailable"))
    }

    fn available(&self) -> io::Result<usize> {
        self.remaining().map(<[u8]>::len)
    }
}

struct Fixture<'a> {
    clock: ManualClock<'a>,
    peers: Vec<Rc<Script>>,
    snapshot_error: Option<&'static str>,
    entry_error: Option<&'static str>,
}

impl<'a> Fixture<'a> {
    fn new(peers: impl IntoIterator<Item = Script>, on_sleep: &'a dyn Fn()) -> Self {
        Self {
            clock: ManualClock::new(on_sleep),
            peers: peers.into_iter().map(Rc::new).collect(),
            snapshot_error: None,
            entry_error: None,
        }
    }

    fn run(
        &self,
        local: impl FnOnce() -> Result<Vec<String>, String>,
        confirm: impl FnOnce(&[String]) -> bool,
        waiting: impl FnOnce(),
    ) -> Result<Option<ExitGuard>, String> {
        coordinate_with(
            self,
            || Ok((1, "test-install".into(), "JchTools.exe".into())),
            local,
            confirm,
            waiting,
            |_| {},
        )
    }
}

impl Clock for Fixture<'_> {
    fn now(&self) -> Instant {
        self.clock.now()
    }

    fn sleep(&self, duration: Duration) {
        self.clock.sleep(duration);
    }
}

struct MemorySnapshot<'a> {
    peers: &'a [Rc<Script>],
    next: usize,
    entry_error: Option<&'static str>,
}

impl ProcessSnapshot for MemorySnapshot<'_> {
    fn advance(&mut self, first: bool, entry: &mut PROCESSENTRY32W) -> io::Result<()> {
        if first {
            self.next = 0;
        }
        let Some(peer) = self.peers.get(self.next) else {
            return Err(self.entry_error.map_or_else(
                || io::Error::from_raw_os_error(ERROR_NO_MORE_FILES.cast_signed()),
                io::Error::other,
            ));
        };
        self.next += 1;
        entry.th32ProcessID = peer.pid;
        entry.th32ParentProcessID = peer.parent_pid;
        for (slot, unit) in entry
            .szExeFile
            .iter_mut()
            .zip(peer.file.encode_utf16().chain(Some(0)))
        {
            *slot = unit;
        }
        Ok(())
    }
}

impl ExitSystem for Fixture<'_> {
    type Process = Rc<Script>;
    type Pipe = MemoryPipe;

    fn dispatch_stop(&self, stop: impl FnOnce() + Send + 'static) -> io::Result<()> {
        for peer in &self.peers {
            if peer.sent.get() == Some(b'R') {
                panic!("窗口停止指令应先于模块的阻塞收尾");
            }
        }
        stop();
        Ok(())
    }

    fn snapshot(&self) -> io::Result<impl ProcessSnapshot> {
        if let Some(error) = self.snapshot_error {
            return Err(io::Error::other(error));
        }
        Ok(MemorySnapshot {
            peers: &self.peers,
            next: 0,
            entry_error: self.entry_error,
        })
    }

    fn verified(&self, pid: u32) -> Result<Self::Process, String> {
        let script = self.peers.iter().find(|peer| peer.pid == pid).unwrap();
        if script.verified {
            Ok(Rc::clone(script))
        } else {
            Err("different installation".into())
        }
    }

    fn verified_in(&self, pid: u32, _directory: &Path) -> Result<Option<Self::Process>, String> {
        let script = self.peers.iter().find(|peer| peer.pid == pid).unwrap();
        if let Some(error) = script.identity_error {
            return Err(error.to_owned());
        }
        if script.verified {
            Ok(Some(Rc::clone(script)))
        } else {
            Ok(None)
        }
    }

    fn open_pipe(&self, name: &str) -> io::Result<Self::Pipe> {
        let pid: u32 = name
            .strip_prefix(r"\\.\pipe\test-install-")
            .unwrap()
            .parse()
            .unwrap();
        let script = self.peers.iter().find(|peer| peer.pid == pid).unwrap();
        match script.opening.get() {
            Opening::Ready => {
                script.opened_at.set(Some(self.now()));
                Ok(MemoryPipe {
                    script: Rc::clone(script),
                    offset: 0,
                })
            }
            Opening::BusyOnce => {
                script.opening.set(Opening::Ready);
                Err(io::Error::from_raw_os_error(ERROR_PIPE_BUSY.cast_signed()))
            }
            Opening::Busy => Err(io::Error::from_raw_os_error(ERROR_PIPE_BUSY.cast_signed())),
            Opening::Missing => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn exited(&self, process: &Self::Process, timeout_ms: u32) -> bool {
        match process.exit_at {
            ExitAt::Never => false,
            ExitAt::Already => true,
            ExitAt::Connecting => timeout_ms >= 500,
            ExitAt::AfterStop(delay) => {
                process.sent.get() == Some(b'S')
                    && self.now().duration_since(process.opened_at.get().unwrap()) >= delay
            }
        }
    }
}

#[test]
fn install_close_commits_busy_window_only_while_the_installer_is_active() {
    for active in [true, false] {
        let fixture = Fixture::new([Script::new(15, "P文件转 Markdown\n".as_bytes())], &|| {});
        let original = fixture.verified(15).unwrap();
        let result = request_install_close_with(&fixture, "test-install", Path::new("fixture"), 15,
            &original, fixture.now() + Duration::from_secs(3), &|| {
                if active { Ok(()) } else { Err("安装已取消".into()) }
            });
        assert_eq!(original.sent.get(), active.then_some(b'S'));
        assert_eq!(result, if active { Ok(()) } else { Err("安装已取消".into()) });
    }
}

#[test]
fn install_close_bounds_the_wait_for_a_window_that_does_not_reply() {
    let fixture = Fixture::new([Script::new(15, b"")], &|| {});
    let original = fixture.verified(15).unwrap();
    let deadline = fixture.now() + Duration::from_secs(3);
    let error = request_install_close_with(&fixture, "test-install", Path::new("fixture"), 15,
        &original, deadline, &|| panic!("未应答不提交正常退出")).unwrap_err();
    assert!(error.contains("超时"));
    assert_eq!(original.sent.get(), None);
    assert_eq!(fixture.now(), deadline);
}

fn no_local_tasks() -> Result<Vec<String>, String> {
    Ok(Vec::new())
}

fn no_confirmation(_: &[String]) -> bool {
    panic!("不应请求确认")
}

fn no_commit() {
    panic!("不应提交退出")
}

#[test]
fn pending_peers_only_are_confirmed_and_cancelled() {
    let _state = TestState::begin();
    let fixture = Fixture::new(
        [
            Script {
                opening: Cell::new(Opening::Missing),
                ..Script::new(1, b"")
            },
            Script {
                file: "Other.exe",
                opening: Cell::new(Opening::Missing),
                ..Script::new(2, b"")
            },
            Script {
                verified: false,
                opening: Cell::new(Opening::Missing),
                ..Script::new(3, b"")
            },
            Script {
                file: "JCHTOOLS.EXE",
                opening: Cell::new(Opening::BusyOnce),
                ack: Ok(b"C\n"),
                ..Script::new(10, b"Pdownload\tsync\t\n")
            },
            Script::new(20, b"B\n"),
            Script {
                preflight: Err(io::ErrorKind::BrokenPipe),
                exit_at: ExitAt::Already,
                ..Script::new(30, b"")
            },
            Script {
                opening: Cell::new(Opening::Missing),
                exit_at: ExitAt::Connecting,
                ..Script::new(40, b"")
            },
        ],
        &|| {},
    );
    let cancelled = fixture
        .run(
            || Ok(vec!["sync".into()]),
            |tasks| {
                assert_eq!(tasks, ["download", "sync"]);
                false
            },
            no_commit,
        )
        .unwrap();
    assert!(cancelled.is_none());
    assert!(!crate::app_exit::paused());
    let decisions: Vec<_> = fixture
        .peers
        .iter()
        .filter_map(|p| p.sent.get().map(|decision| (p.pid, decision)))
        .collect();
    assert_eq!(decisions, [(10, b'C')]);
}

#[test]
fn participant_preflight_failures_do_not_commit_or_hide_the_failed_pid() {
    let _state = TestState::begin();
    let cases = [
        (
            Script {
                preflight: Err(io::ErrorKind::BrokenPipe),
                ..Script::new(5, b"")
            },
            "进程 5：退出通信失败",
        ),
        (Script::new(5, b"Ebusy\n"), "进程 5：busy"),
        (
            Script {
                opening: Cell::new(Opening::Missing),
                ..Script::new(5, b"")
            },
            "进程 5 未提供兼容的退出通道",
        ),
        (
            Script {
                opening: Cell::new(Opening::Busy),
                ..Script::new(5, b"")
            },
            "进程 5 未提供兼容的退出通道",
        ),
        (
            Script {
                server: Some(9),
                ..Script::new(5, b"P\n")
            },
            "无法核实进程 5 的退出通道",
        ),
        (
            Script {
                server: None,
                ..Script::new(5, b"P\n")
            },
            "无法核实进程 5 的退出通道",
        ),
    ];
    for (script, expected) in cases {
        let fixture = Fixture::new([script], &|| {});
        let error = fixture
            .run(no_local_tasks, no_confirmation, no_commit)
            .unwrap_err();
        assert!(error.starts_with(expected), "{error}");
        assert!(!crate::app_exit::exiting().unwrap());
        assert!(!crate::app_exit::paused());
        assert_eq!(fixture.peers[0].sent.get(), None);
    }
}

#[test]
fn snapshot_creation_and_partial_iteration_errors_prevent_commit() {
    let _state = TestState::begin();
    let mut fixture = Fixture::new([Script::new(5, b"P\n")], &|| {});
    for (snapshot, entry, expected) in [
        (Some("snapshot denied"), None, "snapshot denied"),
        (
            None,
            Some("process listing interrupted"),
            "process listing interrupted",
        ),
    ] {
        fixture.snapshot_error = snapshot;
        fixture.entry_error = entry;
        let error = fixture
            .run(no_local_tasks, no_confirmation, no_commit)
            .unwrap_err();
        assert_eq!(error, format!("退出通信失败：{expected}"));
        assert!(!crate::app_exit::paused());
        assert!(!crate::app_exit::exiting().unwrap());
        assert_eq!(fixture.peers[0].sent.get(), None);
    }
}

#[test]
fn stop_errors_are_aggregated_and_gate_survives_peer_timeout_until_retry() {
    let _state = TestState::begin();
    crate::app_exit::host_modules();
    let module_a = crate::app_exit::listen_module(|phase| match phase {
        Phase::Stop => Err("停止模块 A 失败".into()),
        _ => Ok(Vec::new()),
    })
    .unwrap();
    let module_b = crate::app_exit::listen_module(|phase| match phase {
        Phase::Stop => Err("停止模块 B 失败".into()),
        _ => Ok(Vec::new()),
    })
    .unwrap();
    let fixture = Fixture::new(
        [
            Script {
                ack: Ok(b"Estop denied\n"),
                ..Script::new(7, b"P\n")
            },
            Script {
                ack: Ok(b"C\n"),
                ..Script::new(9, b"P\n")
            },
        ],
        &|| {},
    );
    let error = fixture
        .run(no_local_tasks, no_confirmation, || {})
        .unwrap_err();
    assert_eq!(
        error,
        "停止模块 A 失败；停止模块 B 失败；进程 7：stop denied；进程 9：C"
    );
    assert!(fixture
        .peers
        .iter()
        .all(|peer| peer.sent.get() == Some(b'S')));
    assert!(crate::app_exit::exiting().unwrap());
    drop((module_a, module_b));

    let fixture = Fixture::new([Script::new(7, b"P\n")], &|| {});
    let error = fixture
        .run(no_local_tasks, no_confirmation, || {})
        .unwrap_err();
    assert_eq!(error, "仍在安全收尾：主窗口进程 7（等待进程结束）；请稍后从托盘重试");
    assert!(crate::app_exit::exiting().unwrap());

    let fixture = Fixture::new(
        [Script {
            ack: Err(io::ErrorKind::BrokenPipe),
            exit_at: ExitAt::AfterStop(Duration::ZERO),
            ..Script::new(7, b"P\n")
        }],
        &|| {},
    );
    let guard = fixture
        .run(no_local_tasks, no_confirmation, || {})
        .unwrap()
        .unwrap();
    assert_eq!(fixture.peers[0].sent.get(), Some(b'S'));
    drop(guard);
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn cancelled_peer_requires_ack_without_committing_exit() {
    let _state = TestState::begin();
    let fixture = Fixture::new(
        [Script {
            ack: Err(io::ErrorKind::BrokenPipe),
            ..Script::new(7, b"Ptask\n")
        }],
        &|| {},
    );
    let error = fixture
        .run(no_local_tasks, |_| false, no_commit)
        .unwrap_err();
    assert!(error.starts_with("退出通信失败："), "{error}");
    assert_eq!(fixture.peers[0].sent.get(), Some(b'C'));
    assert!(!crate::app_exit::paused());
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn exit_reply_waits_for_fragmented_frame_but_bounds_bad_peer_responses() {
    let clock = ManualClock::new(&|| {});
    let read = |bytes: &[u8]| {
        let mut input = io::Cursor::new(bytes);
        let mut ready = false;
        receive_with(&clock, clock.now() + Duration::from_secs(3), |buffer| {
            if !std::mem::replace(&mut ready, true) {
                return Ok(None);
            }
            input.read(buffer).map(Some)
        })
    };
    // Split a multibyte character across the first 1024-byte read.
    let label = format!("P{}整理", "x".repeat(1022));
    assert_eq!(read(format!("{label}\n").as_bytes()), Ok(label));
    assert_eq!(read(b"\xff\n"), Err("退出响应编码无效".to_owned()));
    assert_eq!(read(b"P"), Err("退出响应无效".to_owned()));
    assert_eq!(read(&[b'x'; 8193]), Err("退出响应无效".to_owned()));
    assert_eq!(
        receive_with(&clock, clock.now() + Duration::from_millis(20), |_| Ok(
            None
        )),
        Err("等待退出响应超时".into())
    );
}

type PhaseLog = Arc<Mutex<Vec<Phase>>>;

fn record_module(
    action: impl Fn(Phase) -> Result<Vec<String>, String> + Send + Sync + 'static,
) -> (PhaseLog, crate::app_exit::ModuleLifetime) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&log);
    let lifetime = crate::app_exit::listen_module(move |phase| {
        recorded.lock().unwrap().push(phase);
        action(phase)
    })
    .unwrap();
    (log, lifetime)
}

#[test]
fn responder_commits_or_cancels_using_the_received_decision() {
    struct ResponderPipe {
        decision: &'static [u8],
        replies: Vec<u8>,
    }
    impl Read for ResponderPipe {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.decision.read(buffer)
        }
    }
    impl Write for ResponderPipe {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.replies.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    for (decision, outcome) in [(b"C", Phase::Cancel), (b"S", Phase::Stop)] {
        let paused = super::super::ExitPause::new(false);
        let mut pipe = ResponderPipe {
            decision,
            replies: Vec::new(),
        };
        let phases = RefCell::new(Vec::new());
        super::super::respond(&mut pipe, false, &paused, &|phase| {
            phases.borrow_mut().push(phase);
            match phase {
                Phase::Prepare => Ok(vec!["本地任务".into()]),
                _ => Ok(Vec::new()),
            }
        })
        .unwrap();
        assert_eq!(phases.into_inner(), [Phase::Prepare, outcome]);
        assert_eq!(
            String::from_utf8(pipe.replies).unwrap(),
            format!("P本地任务\n{}\n", char::from(decision[0]))
        );
        assert_eq!(paused.load(Ordering::Acquire), outcome == Phase::Stop);
    }
}

#[test]
fn busy_modules_prevent_idle_stop_and_join_the_confirmation() {
    let _state = TestState::begin();
    crate::app_exit::host_modules();
    let (phases, _lifetime) = record_module(|phase| match phase {
        Phase::Prepare => Ok(vec!["模块任务".into()]),
        _ => Ok(Vec::new()),
    });
    let clock = ManualClock::new(&|| panic!("忙碌时不应等待"));
    let expected = "后台仍在执行：模块任务；请等待后重试";
    assert_eq!(
        settle_idle_modules_with(&clock, ExitGuard::acquire().unwrap(),
            || panic!("忙碌时不可捕获恢复计划"),
            || panic!("忙碌时不能停止共享引擎")
        ).unwrap_err(), expected
    );
    assert!(!crate::app_exit::exiting().unwrap());
    assert!(!crate::app_exit::paused());
    assert_eq!(*phases.lock().unwrap(), [Phase::Prepare, Phase::Cancel]);

    let fixture = Fixture::new([], &|| {});
    let cancelled = fixture
        .run(
            || Ok(vec!["本地任务".into()]),
            |labels| {
                assert_eq!(labels, ["本地任务", "模块任务"]);
                false
            },
            no_commit,
        )
        .unwrap();
    assert!(cancelled.is_none());
    assert_eq!(
        *phases.lock().unwrap(),
        [Phase::Prepare, Phase::Cancel].repeat(2)
    );
    assert!(!crate::app_exit::paused());
}

#[test]
fn idle_stop_waits_for_module_lifetime_before_handoff() {
    let _state = TestState::begin();
    crate::app_exit::host_modules();
    let (phases, lifetime) = record_module(|_| Ok(Vec::new()));
    let lifetime = RefCell::new(Some(lifetime));
    let release = || {
        assert_eq!(*phases.lock().unwrap(), [Phase::Prepare, Phase::Stop]);
        drop(lifetime.borrow_mut().take());
    };
    let clock = ManualClock::new(&release);
    let guard = settle_idle_modules_with(&clock, ExitGuard::acquire().unwrap(), || {
        assert_eq!(*phases.lock().unwrap(), [Phase::Prepare]);
        Ok(())
    }, || {
        assert!(lifetime.borrow().is_some(), "先确认共享引擎退出再停止模块");
        Ok(())
    }).unwrap();
    assert!(lifetime.borrow().is_none(), "模块完成资源回收后才能交接");
    assert!(crate::app_exit::exiting().unwrap());
    assert!(crate::app_exit::listen_module(|_| Ok(Vec::new())).is_err());
    assert!(ExitGuard::acquire().is_err());
    drop(guard);
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn idle_stop_timeout_and_handoff_failure_keep_exit_gate_until_retry() {
    let _state = TestState::begin();
    crate::app_exit::host_modules();
    let (phases, lifetime) = record_module(|_| Ok(Vec::new()));
    let clock = ManualClock::new(&|| {});
    let start = clock.now();
    let error = settle_idle_modules_with(&clock, ExitGuard::acquire().unwrap(), || Ok(()), || Ok(())).unwrap_err();
    assert!(error.contains("后台模块尚未退出"));
    assert!((Duration::from_secs(10)..=Duration::from_millis(10_030))
        .contains(&clock.now().duration_since(start)));
    assert_eq!(*phases.lock().unwrap(), [Phase::Prepare, Phase::Stop]);
    assert!(crate::app_exit::paused());
    assert!(crate::app_exit::exiting().unwrap());
    drop(lifetime);

    let fixture = Fixture::new([], &|| {});
    let guard = fixture.run(no_local_tasks, no_confirmation, || {}).unwrap().unwrap();
    drop(guard);
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn a_retry_does_not_run_a_committed_module_stop_twice() {
    let _state = TestState::begin();
    crate::app_exit::host_modules();
    let (stopped, stopped_life) = record_module(|_| Ok(Vec::new()));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts = calls.clone();
    let (failed, failed_life) = record_module(move |phase| {
        if phase == Phase::Stop && attempts.fetch_add(1, Ordering::AcqRel) == 0 {
            return Err("正在收尾".into());
        }
        Ok(Vec::new())
    });
    let clock = ManualClock::new(&|| panic!("部分失败立即保留退出门"));
    let reason = settle_idle_modules_with(&clock, ExitGuard::acquire().unwrap(), || Ok(()), || Ok(())).unwrap_err();
    assert!(reason.contains("正在收尾"));
    let lifetimes = RefCell::new(Some((stopped_life, failed_life)));
    let release = || drop(lifetimes.borrow_mut().take());
    let fixture = Fixture::new([], &release);
    let guard = fixture.run(no_local_tasks, no_confirmation, || {}).unwrap().unwrap();
    assert_eq!(*stopped.lock().unwrap(), [Phase::Prepare, Phase::Stop, Phase::Prepare, Phase::Prepare]);
    assert_eq!(*failed.lock().unwrap(), [Phase::Prepare, Phase::Stop, Phase::Prepare, Phase::Prepare, Phase::Stop]);
    drop(guard);
}

#[test]
fn committed_coordinate_waits_for_module_and_peer_before_returning_guard() {
    let _state = TestState::begin();
    crate::app_exit::host_modules();
    let (phases, lifetime) = record_module(|_| Ok(Vec::new()));
    let lifetime = RefCell::new(Some(lifetime));
    let release = || drop(lifetime.borrow_mut().take());
    let fixture = Fixture::new(
        [Script {
            exit_at: ExitAt::AfterStop(Duration::from_millis(60)),
            ..Script::new(7, b"P\n")
        }],
        &release,
    );
    let start = fixture.now();
    let waiting = Cell::new(false);
    let guard = fixture
        .run(
            || Ok(vec!["本地任务".into()]),
            |labels| {
                assert_eq!(labels, ["本地任务"]);
                assert!(crate::app_exit::paused());
                assert!(!stopping());
                true
            },
            || waiting.set(true),
        )
        .unwrap()
        .unwrap();
    assert!(waiting.get());
    assert!(stopping());
    assert_eq!(*phases.lock().unwrap(), [Phase::Prepare, Phase::Prepare, Phase::Stop]);
    assert!(fixture.now() >= start + Duration::from_millis(60));
    assert!(lifetime.borrow().is_none());
    drop(guard);
}

#[test]
fn maintenance_without_approved_idle_windows_never_stops_the_background() {
    for preflight in [b"Pconversion\n".as_slice(), b"Eunknown\n"] {
        let fixture = Fixture::new([Script::new(7, preflight)], &|| {});
        let error = idle_windows_with(&fixture, 1, "test-install", Path::new("JchTools.exe"),
            || panic!("未确认空闲不能提交"),
            || panic!("不能代替用户确认或停止任务"),
        ).unwrap_err();
        assert!(error.contains("尚未确认空闲"));
        assert_eq!(fixture.peers[0].sent.get(), None);
    }
}

#[test]
fn maintenance_release_during_host_stop_never_closes_a_frontend() {
    let fixture = Fixture::new([Script::new(7, b"P\n")], &|| {});
    let cancelled = Cell::new(false);
    let error = idle_windows_with(&fixture, 1, "test-install", Path::new("JchTools.exe"),
        || if cancelled.get() { Err("撤销".into()) } else { Ok(()) },
        || { cancelled.set(true); Ok(()) },
    ).unwrap_err();
    assert_eq!(error, "撤销");
    assert_ne!(fixture.peers[0].sent.get(), Some(b'S'));
}

#[test]
fn maintenance_requires_terminal_exit_even_after_stop_signaled() {
    for (exit, confirmed) in [(ExitAt::Never, false), (ExitAt::AfterStop(Duration::from_millis(90)), true)] {
        let fixture = Fixture::new([Script { exit_at: exit, ..Script::new(7, b"P\n") }], &|| {});
        let result = idle_windows_with(&fixture, 1, "test-install", Path::new("JchTools.exe"),
            || Ok(()), || Ok(()));
        assert_eq!(fixture.peers[0].sent.get(), Some(b'S'));
        if confirmed { assert!(result.is_ok()); }
        else { assert!(result.unwrap_err().contains("尚未确认退出")); }
    }
}

#[test]
fn tray_declines_to_stop_a_new_task_not_in_the_confirmed_snapshot() {
    let _state = TestState::begin();
    let fixture = Fixture::new([Script {
        refreshed: Some(b"Pconversion\tlate clipboard\n"),
        ..Script::new(7, b"Pconversion\n")
    }], &|| {});
    let error = fixture.run(no_local_tasks, |labels| {
        assert_eq!(labels, ["conversion"]);
        true
    }, no_commit).unwrap_err();
    assert!(error.contains("新的任务"));
    assert_ne!(fixture.peers[0].sent.get(), Some(b'S'));
    assert!(!crate::app_exit::paused());
}
#[test]
fn tray_does_not_stop_work_discovered_after_an_empty_preflight() {
    let _state = TestState::begin();
    crate::app_exit::host_modules();
    let sealed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let during_seal = Arc::clone(&sealed);
    let during_cancel = Arc::clone(&sealed);
    let _module = crate::app_exit::listen_sealed_module(
        "定时任务",
        move |phase| {
            assert_ne!(phase, Phase::Stop, "未确认的新任务不得停止");
            if phase == Phase::Cancel {
                during_cancel.store(false, Ordering::Release);
            }
            Ok(Vec::new())
        },
        move || {
            during_seal.store(true, Ordering::Release);
            Ok(vec!["新定时任务".into()])
        },
    )
    .unwrap();
    let fixture = Fixture::new([Script {
        refreshed: Some(b"Pnew work\n"),
        ..Script::new(7, b"P\n")
    }], &|| {});
    let error = fixture.run(no_local_tasks, no_confirmation, no_commit).unwrap_err();
    assert!(error.contains("新定时任务") && error.contains("new work"));
    assert_ne!(fixture.peers[0].sent.get(), Some(b'S'));
    assert!(!sealed.load(Ordering::Acquire));
    assert!(!crate::app_exit::paused());
}

#[test]
fn coordinate_reports_local_module_timeout_and_can_retry_without_tasks() {
    let _state = TestState::begin();
    crate::app_exit::host_modules();
    let (_phases, lifetime) = record_module(|_| Ok(Vec::new()));
    let fixture = Fixture::new([], &|| {});
    let error = fixture
        .run(no_local_tasks, no_confirmation, || {})
        .unwrap_err();
    assert_eq!(error, "仍在安全收尾：后台模块（等待资源释放）；请稍后从托盘重试");
    assert!(crate::app_exit::exiting().unwrap());
    drop(lifetime);
    let guard = fixture
        .run(no_local_tasks, no_confirmation, || {})
        .unwrap()
        .unwrap();
    drop(guard);
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn local_preparation_error_skips_discovery_and_restores_accepting_work() {
    let _state = TestState::begin();
    let error =
        coordinate_checked(|| Err("本地准备失败".into()), no_confirmation, no_commit).unwrap_err();
    assert_eq!(error, "本地准备失败");
    assert!(!crate::app_exit::paused());
    assert!(!crate::app_exit::exiting().unwrap());
    let guard = ExitGuard::acquire().unwrap();
    assert!(settle_idle_modules_with(&ManualClock::new(&|| {}), guard, || Ok(()),
        || Err("引擎终态未知".into())).unwrap_err().contains("引擎终态未知"));
    assert!(!crate::app_exit::paused());
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn peer_without_response_times_out_before_confirmation() {
    let _state = TestState::begin();
    let fixture = Fixture::new([Script::new(5, b"")], &|| {});
    let error = fixture
        .run(no_local_tasks, no_confirmation, no_commit)
        .unwrap_err();
    assert_eq!(error, "进程 5：等待退出响应超时");
    assert!(!crate::app_exit::paused());
    assert!(!crate::app_exit::exiting().unwrap());
    assert_eq!(fixture.peers[0].sent.get(), None);
}

#[test]
fn settle_idle_modules_wrapper_commits_guard_without_local_modules() {
    let _state = TestState::begin();
    let guard =
        settle_idle_modules(ExitGuard::acquire().unwrap(), || Ok(()), || Ok(())).unwrap();
    assert!(crate::app_exit::exiting().unwrap());
    assert!(crate::app_exit::paused());
    drop(guard);
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn idle_windows_skips_peers_that_already_exited_before_handoff() {
    let fixture = Fixture::new(
        [Script { exit_at: ExitAt::Already, ..Script::new(7, b"P\n") }],
        &|| {},
    );
    let active = Cell::new(0);
    let stopped = Cell::new(false);
    idle_windows_with(
        &fixture,
        1,
        "test-install",
        Path::new("JchTools.exe"),
        || {
            active.set(active.get() + 1);
            Ok(())
        },
        || {
            stopped.set(true);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(active.get(), 2);
    assert!(stopped.get());
    assert_eq!(fixture.peers[0].sent.get(), None);
}

#[test]
fn idle_windows_rejects_new_tasks_before_handoff_and_after_stop() {
    {
        let fixture = Fixture::new(
            [Script {
                refreshed: Some(b"Pdownload\n"),
                ..Script::new(7, b"P\n")
            }],
            &|| {},
        );
        let stopped = Cell::new(false);
        let error = idle_windows_with(
            &fixture,
            1,
            "test-install",
            Path::new("JchTools.exe"),
            || panic!("新增任务时不能确认仍空闲"),
            || {
                stopped.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error, "主窗口 7 新增任务；停止后请手动重试安装");
        assert!(!stopped.get());
        assert_eq!(fixture.peers[0].sent.get(), Some(b'R'));
    }
    {
        let fixture = Fixture::new(
            [Script {
                refreshed: Some(b"P\n"),
                later_refresh: Some(b"Pupload\n"),
                ..Script::new(7, b"P\n")
            }],
            &|| {},
        );
        let stopped = Cell::new(false);
        let error = idle_windows_with(
            &fixture,
            1,
            "test-install",
            Path::new("JchTools.exe"),
            || Ok(()),
            || {
                stopped.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error, "主窗口 7 新增任务；停止后请手动重试安装");
        assert!(stopped.get());
        assert_eq!(fixture.peers[0].sent.get(), Some(b'R'));
    }
}

#[test]
fn settle_idle_modules_wrapper_releases_gate_on_snapshot_failure() {
    let _state = TestState::begin();
    let error = settle_idle_modules(
        ExitGuard::acquire().unwrap(),
        || Err("无法冻结窗口".into()),
        || panic!("快照失败后不得停止引擎"),
    )
    .unwrap_err();
    assert_eq!(error, "无法冻结窗口");
    assert!(!crate::app_exit::paused());
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn participant_identity_access_error_prevents_handoff_without_contacting_peer() {
    let _state = TestState::begin();
    let fixture = Fixture::new(
        [Script {
            identity_error: Some("退出通信失败：拒绝访问"),
            ..Script::new(5, b"P\n")
        }],
        &|| {},
    );
    let error = fixture
        .run(no_local_tasks, no_confirmation, no_commit)
        .unwrap_err();
    assert_eq!(error, "退出通信失败：拒绝访问");
    assert_eq!(fixture.peers[0].sent.get(), None);
    assert!(!crate::app_exit::paused());
    assert!(!crate::app_exit::exiting().unwrap());
}

#[test]
fn foreign_participant_identity_is_ignored_during_idle_handoff() {
    let fixture = Fixture::new(
        [Script {
            verified: false,
            ..Script::new(5, b"P\n")
        }],
        &|| {},
    );
    let stopped = Cell::new(false);
    idle_windows_with(
        &fixture,
        1,
        "test-install",
        Path::new("JchTools.exe"),
        || Ok(()),
        || {
            stopped.set(true);
            Ok(())
        },
    )
    .unwrap();
    assert!(stopped.get());
    assert_eq!(fixture.peers[0].sent.get(), None);
}

#[test]
fn snapshot_entries_and_parent_chain_use_injected_process_list() {
    let fixture = Fixture::new(
        [
            Script { file: "Helper.exe", ..Script::new(100, b"") },
            Script { parent_pid: 100, ..Script::new(50, b"") },
            Script { parent_pid: 50, ..Script::new(20, b"") },
            Script { parent_pid: 20, ..Script::new(4, b"") },
        ],
        &|| {},
    );
    let mut entries = Vec::new();
    process_entries_with(&fixture, |entry, name| {
        entries.push((
            entry.th32ProcessID,
            entry.th32ParentProcessID,
            name.to_string_lossy().into_owned(),
        ));
        Ok(())
    })
    .unwrap();
    assert_eq!(
        entries,
        [
            (100, 0, "Helper.exe".to_owned()),
            (50, 100, "JchTools.exe".to_owned()),
            (20, 50, "JchTools.exe".to_owned()),
            (4, 20, "JchTools.exe".to_owned()),
        ]
    );
    assert_eq!(parent_process_with(&fixture, 50).unwrap(), 100);
    assert_eq!(
        parent_process_with(&fixture, 999).unwrap_err(),
        "无法确认维护进程的父进程"
    );
    assert!(descends_from_with(&fixture, 20, 20).unwrap());
    assert!(descends_from_with(&fixture, 20, 100).unwrap());
    assert!(!descends_from_with(&fixture, 20, 999).unwrap());
    assert!(descends_from_with(&fixture, 999, 20).is_err());
}

#[test]
fn snapshot_adapter_errors_and_early_visit_stop_block_handoff() {
    let mut fixture = Fixture::new([Script::new(5, b"")], &|| {});
    fixture.snapshot_error = Some("snapshot denied");
    assert_eq!(
        process_entries_with(&fixture, |_, _| panic!("失败后不应访问条目")).unwrap_err(),
        "退出通信失败：snapshot denied"
    );

    let calls = Cell::new(0);
    fixture.snapshot_error = None;
    fixture.entry_error = Some("process listing interrupted");
    assert_eq!(
        process_entries_with(&fixture, |_, _| {
            calls.set(calls.get() + 1);
            Ok(())
        })
        .unwrap_err(),
        "退出通信失败：process listing interrupted"
    );
    assert_eq!(calls.get(), 1);

    let fixture = Fixture::new([Script::new(5, b"")], &|| {});
    let calls = Cell::new(0);
    assert_eq!(
        process_entries_with(&fixture, |_, _| {
            calls.set(calls.get() + 1);
            Err("停止进程遍历".into())
        })
        .unwrap_err(),
        "停止进程遍历"
    );
    assert_eq!(calls.get(), 1);
}

#[test]
fn native_snapshot_and_wait_results_map_only_success_and_signaled() {
    let denied = || io::Error::from_raw_os_error(5);
    let error = snapshot_handle(INVALID_HANDLE_VALUE, denied).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(5));
    let raw = snapshot_handle(std::ptr::null_mut(), || panic!("有效句柄不应读取错误")).unwrap();
    assert!(raw.is_null());

    let seen = Cell::new(None);
    let error = advance_process(
        true,
        |first| {
            seen.set(Some(first));
            0
        },
        denied,
    )
    .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(5));
    assert_eq!(seen.get(), Some(true));
    seen.set(None);
    advance_process(
        false,
        |first| {
            seen.set(Some(first));
            1
        },
        || panic!("成功不应读取错误"),
    )
    .unwrap();
    assert_eq!(seen.get(), Some(false));

    let timeout = Cell::new(None);
    assert!(wait_exited(
        |ms| {
            timeout.set(Some(ms));
            WAIT_OBJECT_0
        },
        25,
    ));
    assert_eq!(timeout.get(), Some(25));
    assert!(!wait_exited(|_| 1, 25));
}

#[test]
fn pipe_server_identity_rejects_query_failure_and_preserves_pid() {
    let error = pipe_server_pid(|_| 0, || io::Error::from_raw_os_error(5)).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(5));
    let pid = pipe_server_pid(
        |server| {
            *server = 42;
            1
        },
        || panic!("成功不应读取错误"),
    )
    .unwrap();
    assert_eq!(pid, 42);
}
