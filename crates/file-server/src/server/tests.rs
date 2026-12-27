#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::Item;
use std::cell::{Cell, RefCell};
use tempfile::TempDir;

impl ListenerSet for u16 {
    fn activate(&mut self) {}
    fn resume(&self) {}
}

struct Harness {
    runtime: Runtime<u16, usize>,
    root: TempDir,
    stored: RefCell<Result<Config, String>>,
    reads: Cell<usize>,
    attempts: RefCell<Vec<u16>>,
    closed: RefCell<Vec<usize>>,
    busy_port: Cell<Option<u16>>,
    write_fails: Cell<bool>,
    unavailable: RefCell<Option<String>>,
}

impl Harness {
    fn new(stored: Result<Config, String>) -> Self {
        Self {
            runtime: Runtime::new(),
            root: tempfile::tempdir().unwrap(),
            stored: RefCell::new(stored),
            reads: Cell::new(0),
            attempts: RefCell::new(Vec::new()),
            closed: RefCell::new(Vec::new()),
            busy_port: Cell::new(None),
            write_fails: Cell::new(false),
            unavailable: RefCell::new(None),
        }
    }

    fn acquire(&self) -> Result<File, String> {
        lock(&self.root.path().join("file-server.lock"))
    }

    fn load(&self) -> Result<Config, String> {
        self.reads.set(self.reads.get() + 1);
        self.stored.borrow().clone()
    }

    fn bind(&self, port: u16) -> io::Result<u16> {
        self.attempts.borrow_mut().push(port);
        if self.busy_port.get() == Some(port) {
            Err(io::ErrorKind::AddrInUse.into())
        } else {
            Ok(port)
        }
    }

    fn launch(&self) {
        let _operation = self.runtime.operation();
        if self.runtime.state().gate == Gate::Dormant {
            self.runtime.state().gate = Gate::Open;
        }
        self.runtime.initialize(|| self.acquire(), || self.load(), |port| self.bind(port));
    }

    fn apply(&self, draft: Config) -> Result<(), String> {
        self.submit(|| Ok(draft))
    }

    fn submit(&self, draft: impl FnOnce() -> Result<Config, String>) -> Result<(), String> {
        self.runtime.apply_with(|| self.acquire(), || self.load(), draft, |port| self.bind(port), |config| {
            if self.write_fails.get() {
                return Err("模拟持久化失败".into());
            }
            *self.stored.borrow_mut() = Ok(config.clone());
            Ok(())
        }, |socket| self.closed.borrow_mut().push(*socket), |file| {
            if self.unavailable.borrow().as_deref() == Some(file) {
                Err("本地卷暂时不可访问".into())
            } else {
                crate::availability(file)
            }
        })
    }

    fn exit(&self, phase: Phase) -> Vec<String> {
        self.runtime.exit(phase, |socket| self.closed.borrow_mut().push(*socket))
    }

    fn status(&self) -> (Status, String) {
        self.runtime.state().status()
    }

    fn accept(&self, socket: usize) -> Option<(u64, usize)> {
        let mut state = self.runtime.state();
        if !state.accepting() {
            return None;
        }
        let slot = state.available_slot()?;
        state.reserve(slot, socket);
        Some((state.generation, slot))
    }

    fn lookup(&self, work: (u64, usize), target: &str) -> Option<(String, bool)> {
        let key = request_key(target);
        self.runtime.state().lookup(work.0, work.1, key.as_deref())
    }

    fn finish(&self, work: (u64, usize)) {
        self.runtime.state().finish(work.1);
    }

    fn current(&self) -> Config {
        self.stored.borrow().clone().unwrap()
    }
}

fn draft(revision: u64, port: u16, path: &str) -> Config {
    Config {
        revision,
        port,
        items: vec![Item {
            ip: "192.0.2.1".into(),
            path: path.into(),
            file: r"C:\jchtools-test-never-created\report.bin".into(),
        }],
    }
}

#[test]
fn observing_temporary_runtime_never_loads_or_binds() {
    let controller = Controller::new();
    assert!(controller.status().contains("仅随常驻后台运行"));
    let host = Harness::new(Ok(draft(9, 47863, "/old")));
    assert_eq!(host.status().0, Status::Disabled);
    assert!(host.apply(draft(9, 47864, "/new")).is_err());
    assert_eq!(host.current().revision, 9);
    assert_eq!(host.reads.get(), 0);
    assert!(host.attempts.borrow().is_empty());
    assert!(host.exit(Phase::Prepare).is_empty());
    host.exit(Phase::Cancel);
    assert_eq!(host.status().0, Status::Disabled);
}

#[test]
fn resident_restores_once_and_empty_config_does_not_bind() {
    let host = Harness::new(Ok(Config::default()));
    host.runtime.state().gate = Gate::Open;
    assert_eq!(host.status().0, Status::Starting);
    host.launch();
    host.launch();
    assert_eq!(host.reads.get(), 1);
    assert_eq!(host.status().0, Status::Disabled);
    assert!(host.attempts.borrow().is_empty());
    host.apply(draft(0, 47863, "/first")).unwrap();
    assert_eq!(host.current().revision, 1);
    assert_eq!(host.status().0, Status::Ready);
    assert!(host.status().1.contains("47863"));
    assert_eq!(*host.attempts.borrow(), [47863]);
    let restarted = Harness::new(Ok(host.current()));
    restarted.launch();
    restarted.launch();
    assert_eq!(restarted.reads.get(), 1);
    assert_eq!(*restarted.attempts.borrow(), [47863]);
    assert!(restarted.lookup(restarted.accept(1).unwrap(), "/first").is_some());
}

#[test]
fn a_first_bind_failure_saves_and_allows_explicit_retry() {
    let host = Harness::new(Ok(Config::default()));
    host.busy_port.set(Some(47863));
    host.launch();
    host.apply(draft(0, 47863, "/first")).unwrap();
    let (status, reason) = host.status();
    assert_eq!(status, Status::Failed);
    assert!(reason.contains("未监听") && reason.contains("47863") && reason.contains("修改端口"));
    let saved = host.current();
    assert_eq!(saved.revision, 1);
    let restarted = Harness::new(Ok(saved));
    restarted.busy_port.set(Some(47863));
    restarted.launch();
    assert_eq!(restarted.status().0, Status::Failed);
    restarted.busy_port.set(None);
    restarted.apply(restarted.current()).unwrap();
    assert_eq!(restarted.current().revision, 2);
    assert_eq!(restarted.status().0, Status::Ready);
}

#[test]
fn a_failed_change_reports_both_ports_and_retires_nothing() {
    let host = Harness::new(Ok(draft(3, 47863, "/old")));
    host.launch();
    let late = host.accept(1).unwrap();
    host.busy_port.set(Some(47864));
    let error = host.apply(draft(3, 47864, "/new")).unwrap_err();
    assert!(error.contains("47864") && error.contains("原端口 47863 仍在监听"));
    assert_eq!(host.status(), (Status::Failed, error));
    assert_eq!(host.current(), draft(3, 47863, "/old"));
    assert!(host.lookup(late, "/old").is_some());
    assert!(host.closed.borrow().is_empty());
    host.apply(draft(3, 47865, "/new")).unwrap();
    assert_eq!(host.status().0, Status::Ready);
    assert!(host.status().1.contains("47865"));
    assert_eq!(*host.attempts.borrow(), [47863, 47864, 47865]);
}

#[test]
fn validation_storage_and_stale_errors_do_not_partially_publish() {
    let host = Harness::new(Ok(draft(1, 47863, "/old")));
    host.launch();
    assert!(host.submit(|| Err("草稿无效".into())).is_err());
    assert!(host.apply(draft(1, 47864, "/../relative")).is_err());
    assert_eq!(*host.attempts.borrow(), [47863]);
    host.write_fails.set(true);
    assert!(host.apply(draft(1, 47864, "/new")).unwrap_err().contains("持久化失败"));
    assert_eq!(host.current(), draft(1, 47863, "/old"));
    assert!(host.lookup(host.accept(1).unwrap(), "/new").is_none());
    assert!(host.lookup(host.accept(2).unwrap(), "/old").is_some());
    host.write_fails.set(false);
    host.apply(draft(1, 47864, "/new")).unwrap();
    // A lost save reply is resolved by reading the saved revision; a replay cannot publish twice.
    assert_eq!(host.current().revision, 2);
    assert!(host.apply(draft(1, 47864, "/new")).is_err());
    assert_eq!(*host.attempts.borrow(), [47863, 47864, 47864]);
    assert_eq!(host.current().revision, 2);
}

#[test]
fn corrupt_config_is_not_overwritten_until_recovered_and_restarted() {
    let host = Harness::new(Err("配置损坏".into()));
    host.launch();
    assert_eq!(host.status().0, Status::Failed);
    assert!(host.status().1.contains("配置损坏"));
    assert!(host.attempts.borrow().is_empty());
    assert!(host.apply(draft(0, 47863, "/replacement")).is_err());
    assert_eq!(*host.stored.borrow(), Err("配置损坏".into()));

    let restarted = Harness::new(Ok(Config::default()));
    restarted.launch();
    restarted.apply(draft(0, 47863, "/replacement")).unwrap();
    assert_eq!(restarted.status().0, Status::Ready);
    assert!(restarted.lookup(restarted.accept(0).unwrap(), "/replacement/updated-at").unwrap().1);
}

#[test]
fn swapping_routes_keeps_port_but_late_requests_see_only_new_paths() {
    let host = Harness::new(Ok(draft(1, 47863, "/old")));
    host.launch();
    let same_port = host.accept(1).unwrap();
    let new_mapping = host.accept(2).unwrap();
    host.apply(draft(1, 47863, "/new")).unwrap();
    assert_eq!(*host.attempts.borrow(), [47863]);
    assert!(host.lookup(same_port, "/old").is_none());
    assert!(host.lookup(new_mapping, "/new").is_some());
    let old_listener = host.accept(3).unwrap();
    host.apply(draft(2, 47864, "/new")).unwrap();
    assert_eq!(*host.closed.borrow(), [1, 3]);
    assert!(host.lookup(old_listener, "/new").is_none());
    host.busy_port.set(Some(47865));
    host.apply(Config { revision: 3, port: 47865, items: Vec::new() }).unwrap();
    assert_eq!(*host.attempts.borrow(), [47863, 47864]);
    assert_eq!(host.status().0, Status::Disabled);
    assert!(host.status().1.contains("未配置发布项"));
}

#[test]
fn removing_one_publication_revokes_both_urls_and_keeps_the_other_file() {
    let root = tempfile::tempdir().unwrap();
    let withdrawn = root.path().join("withdrawn.bin");
    let retained = root.path().join("retained.bin");
    std::fs::write(&withdrawn, b"withdrawn contents").unwrap();
    std::fs::write(&retained, b"retained contents").unwrap();
    let withdrawn_path = withdrawn.to_str().unwrap().to_owned();
    let retained_path = retained.to_str().unwrap().to_owned();
    let mut initial = draft(1, 47863, "/withdrawn");
    initial.items[0].file = withdrawn_path.clone();
    initial.items.push(Item {
        ip: "192.0.2.2".into(),
        path: "/retained".into(),
        file: retained_path.clone(),
    });
    let host = Harness::new(Ok(initial));
    host.launch();
    *host.unavailable.borrow_mut() = Some(retained_path.clone());
    assert_eq!(host.status().0, Status::Ready);
    for (target, metadata) in [("/withdrawn", false), ("/withdrawn/updated-at", true)] {
        let active = host.accept(0).unwrap();
        assert_eq!(host.lookup(active, target), Some((withdrawn_path.clone(), metadata)));
        host.finish(active);
    }
    let pending_download = host.accept(1).unwrap();
    let pending_query = host.accept(2).unwrap();

    let mut changed = host.current();
    changed.items[0].file.clone_from(&retained_path);
    assert!(host.apply(changed).unwrap_err().contains("第 1 项"));
    assert_eq!(host.current().items.len(), 2);

    let mut updated = host.current();
    updated.items.remove(0);
    host.apply(updated).unwrap();

    assert_eq!(host.lookup(pending_download, "/withdrawn"), None);
    assert_eq!(host.lookup(pending_query, "/withdrawn/updated-at"), None);
    for (socket, target) in [(3, "/withdrawn"), (4, "/withdrawn/updated-at")] {
        assert_eq!(host.lookup(host.accept(socket).unwrap(), target), None);
    }
    assert_eq!(
        host.lookup(host.accept(5).unwrap(), "/retained"),
        Some((retained_path.clone(), false))
    );
    assert_eq!(
        host.lookup(host.accept(6).unwrap(), "/retained/updated-at"),
        Some((retained_path, true))
    );
    assert_eq!(std::fs::read(withdrawn).unwrap(), b"withdrawn contents");
    assert_eq!(std::fs::read(retained).unwrap(), b"retained contents");
}

#[test]
fn exit_can_resume_or_cancel_transfers_without_making_idle_listeners_busy() {
    let host = Harness::new(Ok(draft(1, 47863, "/file")));
    host.launch();
    assert!(host.exit(Phase::Prepare).is_empty());
    assert_eq!(host.status().0, Status::Stopping);
    host.exit(Phase::Cancel);
    assert_eq!(host.status().0, Status::Ready);
    let waiting = host.accept(3).unwrap();
    let busy = host.exit(Phase::Prepare);
    assert_eq!(busy, ["文件服务器正在处理请求"]);
    assert!(host.accept(1).is_none());
    assert!(host.closed.borrow().is_empty());
    assert!(host.lookup(waiting, "/file").is_some());
    assert!(host.apply(draft(1, 47863, "/other")).is_err());
    host.finish(waiting);
    assert!(host.exit(Phase::Prepare).is_empty());
    host.exit(Phase::Cancel);
    let two = host.accept(2).unwrap();
    let waiting = host.accept(3).unwrap();
    assert!(host.lookup(two, "/file").is_some());
    assert_eq!(host.exit(Phase::Prepare), busy);
    host.exit(Phase::Cancel);
    assert!(!host.runtime.cancelled.load(Ordering::Acquire));
    assert!(host.closed.borrow().is_empty());
    assert!(host.lookup(waiting, "/file").is_some());
    let resumed = host.accept(4).unwrap();
    assert!(host.lookup(resumed, "/file").is_some());
    host.exit(Phase::Stop);
    host.exit(Phase::Cancel);
    assert_eq!(host.status().0, Status::Disabled);
    assert!(host.runtime.cancelled.load(Ordering::Acquire));
    assert_eq!(*host.closed.borrow(), [2, 3, 4]);
    assert_eq!(*host.attempts.borrow(), [47863]);
    assert!(host.acquire().is_err());
    for work in [two, waiting, resumed] { host.finish(work); }
    assert!(host.acquire().is_ok());
}

#[test]
fn full_connections_reject_with_503_without_affecting_other_transfers() {
    let host = Harness::new(Ok(draft(1, 47863, "/file")));
    host.launch();
    let work: Vec<_> = (0..MAX_CONNECTIONS).map(|socket| host.accept(socket).unwrap()).collect();
    assert!(host.accept(99).is_none());
    let mut response = Vec::new();
    assert!(reject_busy(&mut response));
    assert!(response.starts_with(b"HTTP/1.1 503 "));
    assert!(response.ends_with(b"\r\n\r\n"));
    assert!(!reject_busy(&mut &mut [0u8; 8][..]));
    host.finish(work[0]);
    let new = host.accept(99).unwrap();
    assert!(host.lookup(work[1], "/file").is_some());
    assert!(host.lookup(new, "/file").is_some());
    assert!(host.closed.borrow().is_empty());
}

#[test]
fn a_user_state_lock_prevents_another_session_from_loading_or_publishing() {
    let host = Harness::new(Ok(draft(1, 47863, "/file")));
    let other = host.acquire().unwrap();
    host.launch();
    assert_eq!(host.status().0, Status::Failed);
    assert!(host.status().1.contains("另一个会话"));
    assert!(host.apply(draft(1, 47864, "/else")).is_err());
    assert_eq!(host.reads.get(), 0);
    assert!(host.attempts.borrow().is_empty());
    assert_eq!(host.current().revision, 1);
    drop(other);
    assert!(host.acquire().is_ok());
    assert!(lock(host.root.path()).unwrap_err().contains("无法锁定用户配置"));
}

#[test]
fn diagnostics_associate_route_decisions_with_committed_revision_and_actual_port() {
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false)
        .with_max_level(tracing::Level::DEBUG).with_writer(move || writer.clone()).finish();
    tracing::subscriber::with_default(subscriber, || {
        let host = Harness::new(Ok(Config::default()));
        host.launch();
        host.apply(draft(0, 47863, "/first")).unwrap();
        host.busy_port.set(Some(47864));
        assert!(host.apply(draft(1, 47864, "/second")).is_err());
        assert!(host.lookup(host.accept(1).unwrap(), "/first?PRIVATE_QUERY").is_some());
    });
    let logs = log.0.lock().unwrap();
    let text = std::str::from_utf8(&logs).unwrap();
    for (event, facts) in [
        ("file_server_config_committed", ["revision=1", "port=Some(47863)"]),
        ("file_server_bind_failed", ["port=47864", "actual_port=Some(47863)"]),
        ("file_server_route_matched", ["revision=1", "path=/first"]),
    ] {
        assert!(text.lines().any(|line| line.contains(event) && facts.into_iter().all(|fact| line.contains(fact))), "{text}");
    }
    assert!(!text.contains("PRIVATE_QUERY"));
}
