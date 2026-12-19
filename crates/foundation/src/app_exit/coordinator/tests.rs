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
        PAUSED.store(false, Ordering::Release);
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
        let bytes = if self.script.sent.get().is_some() {
            self.script.ack
        } else {
            self.script.preflight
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
    assert_eq!(error, "进程 7 仍在收尾，请稍后重试");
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
        let paused = std::sync::atomic::AtomicBool::new(false);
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
    assert_eq!(check_idle_modules().unwrap_err(), expected);
    assert_eq!(
        stop_idle_modules_with(&clock, || panic!("忙碌时不能交接")).unwrap_err(),
        expected
    );
    assert!(!crate::app_exit::exiting().unwrap());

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
        [Phase::Prepare, Phase::Cancel].repeat(3)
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
    let guard = stop_idle_modules_with(&clock, || {
        assert!(lifetime.borrow().is_none(), "模块完成资源回收后才能交接");
        Ok(())
    })
    .unwrap();
    assert!(crate::app_exit::exiting().unwrap());
    assert_eq!(
        stop_idle_modules(|| panic!("已有守卫时不得再次交接")).unwrap_err(),
        "秒启工具箱正在退出"
    );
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
    let error = stop_idle_modules_with(&clock, || panic!("模块未退出不能交接")).unwrap_err();
    assert_eq!(error, "后台模块尚未退出，请稍后重试");
    assert!((Duration::from_secs(10)..=Duration::from_millis(10_030))
        .contains(&clock.now().duration_since(start)));
    assert_eq!(*phases.lock().unwrap(), [Phase::Prepare, Phase::Stop]);
    assert!(crate::app_exit::paused());
    assert!(crate::app_exit::exiting().unwrap());
    drop(lifetime);

    let error = stop_idle_modules_with(&clock, || Err("升级交接失败".into())).unwrap_err();
    assert_eq!(error, "升级交接失败");
    assert!(crate::app_exit::exiting().unwrap());
    let guard = stop_idle_modules_with(&clock, || Ok(())).unwrap();
    drop(guard);
    assert!(!crate::app_exit::exiting().unwrap());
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
                true
            },
            || waiting.set(true),
        )
        .unwrap()
        .unwrap();
    assert!(waiting.get());
    assert_eq!(*phases.lock().unwrap(), [Phase::Prepare, Phase::Stop]);
    assert!(fixture.now() >= start + Duration::from_millis(60));
    assert!(lifetime.borrow().is_none());
    drop(guard);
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
    assert_eq!(error, "后台模块仍在收尾，请稍后重试");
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
    check_idle_modules().unwrap();
    assert!(!crate::app_exit::paused());
}
