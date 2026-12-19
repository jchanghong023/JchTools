#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use std::ptr::null_mut;

fn dummy_file(dir: &Path) -> File {
    File::create(dir.join("dummy")).unwrap()
}

fn session(dir: &Path, state: State, since: Instant) -> Session<File> {
    Session {
        pipe: dummy_file(dir),
        request_id: "test".into(),
        since,
        state,
    }
}

fn server_with(sessions: Vec<Session<File>>) -> Server {
    Server {
        name: vec![0],
        descriptor: Descriptor(null_mut()),
        listener: None,
        sessions,
    }
}

#[test]
fn create_pipe_failure() {
    let descriptor = Descriptor(null_mut());
    assert!(
        create_pipe(&[0], &descriptor, true).is_err(),
        "空管道名必须失败，不创建真实通道"
    );
}

#[test]
fn session_poll_times_out_and_rejects_non_pipe_file() {
    let dir = tempfile::tempdir().unwrap();
    let old = Instant::now()
        .checked_sub(Duration::from_secs(61))
        .expect("测试机器开机时长应超过上限");
    let mut timed_out = session(dir.path(), State::Waiting(1), old);
    let stale_request = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
    let mut slow = session(dir.path(), State::Request, stale_request);
    let diagnostics = crate::trace_fixture::events(|| {
        assert!(!timed_out.poll(), "关联任务后达到最长等待时间即断开");
        assert!(!slow.poll(), "请求阶段超过 1 秒即淘汰");
    });
    let durations: Vec<_> = diagnostics
        .iter()
        .filter(|event| event.get("stage") == Some("timeout"))
        .filter_map(|event| event.get("elapsed_ms")?.parse::<u64>().ok())
        .collect();
    assert!(
        matches!(&durations[..], [attached, request] if *attached >= 61_000 && *request >= 2_000)
    );

    let mut regular = session(dir.path(), State::Request, Instant::now());
    assert!(!regular.poll(), "普通文件不是管道，读取必须拒绝");
}

#[test]
fn server_ready_waiting_attach_finish_reject_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let now = Instant::now();
    let mut server = server_with(vec![
        session(dir.path(), State::Ready, now),
        session(dir.path(), State::Waiting(7), now),
        session(dir.path(), State::Request, now),
    ]);
    assert!(server.ready());
    assert!(server.waiting(7));
    assert!(!server.waiting(8));

    server.attach_ready(9);
    assert!(!server.ready());
    assert!(server.waiting(9));
    assert!(server.waiting(7), "已有等待者不被改写");

    server.finish(7, true);
    server.finish(9, false);
    server.finish(404, true);
    assert!(matches!(server.sessions[0].state, State::Reply(false)));
    assert!(matches!(server.sessions[1].state, State::Reply(true)));

    server.sessions[2].state = State::Ready;
    server.reject_ready();
    assert!(matches!(server.sessions[2].state, State::Reply(false)));
    assert!(!server.ready());
}

#[test]
fn server_poll_retains_only_live_sessions_and_stops_at_bad_listener() {
    let dir = tempfile::tempdir().unwrap();
    let stale = Instant::now().checked_sub(Duration::from_secs(61)).unwrap();
    let mut server = server_with(vec![session(dir.path(), State::Waiting(1), stale)]);
    server.listener = Some(dummy_file(dir.path()));
    server.poll();
    assert!(server.sessions.is_empty(), "超时会话被淘汰");
    assert!(
        server.listener.is_none(),
        "非管道监听句柄接收失败后停止，不重复创建通道"
    );
}

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

pub(crate) const USER: &str = "S-1-5-18-session-41";
pub(crate) const PID: u32 = 42;

#[derive(Default)]
pub(crate) struct Peer {
    pub(crate) incoming: VecDeque<u8>,
    pub(crate) outgoing: Vec<u8>,
    pub(crate) disconnected: bool,
    pub(crate) server_closed: bool,
    connect_error: Option<u32>,
    peer_pid: Option<u32>,
    mode_fails: bool,
    pending_reads: bool,
    read_fails: bool,
    write_fails: bool,
    blocked_write: bool,
}

pub(crate) struct MemPipe(Rc<RefCell<Peer>>);

thread_local! {
    static CONNECTING: RefCell<VecDeque<io::Result<MemPipe>>> = const { RefCell::new(VecDeque::new()) };
}

pub(crate) fn enqueue(peer: MemPipe) {
    CONNECTING.with_borrow_mut(|queue| queue.push_back(Ok(peer)));
}

pub(crate) fn peer(data: impl IntoIterator<Item = u8>) -> (MemPipe, Rc<RefCell<Peer>>) {
    let peer = Rc::new(RefCell::new(Peer {
        incoming: data.into_iter().collect(),
        peer_pid: Some(PID),
        ..Peer::default()
    }));
    (MemPipe(Rc::clone(&peer)), peer)
}

pub(crate) fn client() -> Rc<RefCell<Peer>> {
    let (pipe, peer) = peer([REQUEST]);
    enqueue(pipe);
    peer
}

impl Drop for MemPipe {
    fn drop(&mut self) {
        self.0.borrow_mut().server_closed = true;
    }
}

fn queued_pipe() -> io::Result<MemPipe> {
    CONNECTING
        .with_borrow_mut(|queue| queue.pop_front())
        .unwrap_or_else(|| Err(io::ErrorKind::NotFound.into()))
}

impl Read for MemPipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.borrow_mut().incoming.read(buffer)
    }
}

impl Write for MemPipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut peer = self.0.borrow_mut();
        if peer.write_fails {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if peer.blocked_write {
            return Ok(0);
        }
        peer.outgoing.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Pipe for MemPipe {
    fn open(_: &str) -> io::Result<Self> {
        queued_pipe()
    }
    fn create(_: &[u16], _: &Descriptor, _: bool) -> io::Result<Self> {
        queued_pipe()
    }

    fn peer_pid(&self, _: bool) -> io::Result<u32> {
        self.0
            .borrow()
            .peer_pid
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }
    fn nowait(&self) -> io::Result<()> {
        if self.0.borrow().mode_fails {
            Err(io::ErrorKind::PermissionDenied.into())
        } else {
            Ok(())
        }
    }
    fn connect(&self) -> io::Result<()> {
        self.0.borrow().connect_error.map_or(Ok(()), |code| {
            Err(io::Error::from_raw_os_error(code.cast_signed()))
        })
    }
    fn available(&self) -> io::Result<u32> {
        let peer = self.0.borrow();
        if peer.disconnected || peer.read_fails {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if peer.pending_reads {
            return Ok(0);
        }
        Ok(peer.incoming.len().try_into().unwrap())
    }
}

#[test]
fn requester_sends_one_byte_and_accepts_only_matching_success_reply() {
    let root = Path::new("requester");
    for (bytes, accepted) in [
        (vec![OK], true),
        (vec![FAILED], false),
        (vec![b'?'], false),
        (vec![OK, OK], false),
    ] {
        let (pipe, peer) = peer(bytes);
        enqueue(pipe);
        assert_eq!(
            request_with::<MemPipe>(root, PID, &|| false, || Ok(USER)),
            accepted
        );
        assert_eq!(peer.borrow().outgoing, [REQUEST]);
    }
    for (pid, fails_mode) in [(Some(99), false), (None, false), (Some(PID), true)] {
        let (pipe, peer) = peer([OK]);
        peer.borrow_mut().peer_pid = pid;
        peer.borrow_mut().mode_fails = fails_mode;
        enqueue(pipe);
        assert!(!request_with::<MemPipe>(root, PID, &|| false, || Ok(USER)));
        assert!(
            peer.borrow().outgoing.is_empty(),
            "身份或模式失败不得投递请求"
        );
    }
    assert!(!request_with::<MemPipe>(root, PID, &|| false, || Ok(
        "invalid-user"
    )));
    assert!(
        !request_with::<MemPipe>(root, PID, &|| false, || Ok(USER)),
        "不存在的服务器不能成功"
    );
}

#[test]
fn requester_retries_busy_and_checks_cancel_before_send_and_while_waiting() {
    use std::cell::Cell;
    let root = Path::new("requester");
    CONNECTING.with_borrow_mut(|queue| {
        queue.push_back(Err(io::Error::from_raw_os_error(
            ERROR_PIPE_BUSY.cast_signed(),
        )))
    });
    let (pipe, received) = peer([OK]);
    enqueue(pipe);
    assert!(request_with::<MemPipe>(root, PID, &|| false, || Ok(USER)));
    assert_eq!(received.borrow().outgoing, [REQUEST]);

    for cancel_at in [1, 2, 3, 4] {
        let calls = Cell::new(0);
        let (pipe, received) = peer([OK]);
        enqueue(pipe);
        assert!(!request_with::<MemPipe>(
            root,
            PID,
            &|| {
                calls.set(calls.get() + 1);
                calls.get() >= cancel_at
            },
            || Ok(USER)
        ));
        assert_eq!(
            received.borrow().outgoing.len(),
            usize::from(cancel_at >= 3)
        );
        if cancel_at == 1 {
            drop(queued_pipe().unwrap());
        }
    }

    let (pipe, received) = peer([]);
    received.borrow_mut().write_fails = true;
    enqueue(pipe);
    assert!(!request_with::<MemPipe>(root, PID, &|| false, || Ok(USER)));

    let (pipe, received) = peer([]);
    received.borrow_mut().read_fails = true;
    enqueue(pipe);
    assert!(!request_with::<MemPipe>(root, PID, &|| false, || Ok(USER)));
    assert_eq!(received.borrow().outgoing, [REQUEST]);

    let (pipe, received) = peer([]);
    received.borrow_mut().pending_reads = true;
    enqueue(pipe);
    let calls = Cell::new(0);
    assert!(!request_with::<MemPipe>(
        root,
        PID,
        &|| {
            calls.set(calls.get() + 1);
            calls.get() >= 4
        },
        || Ok(USER)
    ));
    assert_eq!(received.borrow().outgoing, [REQUEST]);
}

#[test]
fn server_discards_departed_and_invalid_clients_and_finishes_only_attached_group() {
    let root = Path::new("server");
    let (gone, departed) = peer([]);
    departed.borrow_mut().connect_error = Some(ERROR_NO_DATA);
    enqueue(gone);
    let (invalid, garbage) = peer([REQUEST, b'?']);
    enqueue(invalid);
    let first = client();
    let (connected, second) = peer([REQUEST]);
    second.borrow_mut().connect_error = Some(ERROR_PIPE_CONNECTED);
    enqueue(connected);
    let mut server = Server::<MemPipe>::new_with(root, Ok(USER)).unwrap();
    server.poll();
    assert!(departed.borrow().server_closed);
    assert!(garbage.borrow().server_closed);
    assert!(server.ready());

    server.attach_ready(10);
    assert!(server.waiting(10));
    let third = client();
    server.poll();
    server.reject_ready();
    server.finish(99, false);
    server.poll();
    assert_eq!(third.borrow().outgoing, [FAILED]);
    assert!(first.borrow().outgoing.is_empty());

    first.borrow_mut().blocked_write = true;
    second.borrow_mut().disconnected = true;
    server.finish(10, true);
    server.poll();
    assert!(
        first.borrow().outgoing.is_empty(),
        "阻塞的响应可在后续轮询重试"
    );
    assert!(second.borrow().server_closed, "取消等待不会保留响应会话");
    first.borrow_mut().blocked_write = false;
    server.poll();
    server.poll();
    assert_eq!(first.borrow().outgoing, [OK]);
}

#[test]
fn server_leaves_idle_listener_in_place_and_limits_admitted_waiters() {
    let root = Path::new("server");
    let (listener, status) = peer([REQUEST]);
    status.borrow_mut().connect_error = Some(ERROR_PIPE_LISTENING);
    enqueue(listener);
    let mut server = Server::<MemPipe>::new_with(root, Ok(USER)).unwrap();
    server.poll();
    assert!(!server.ready());
    assert!(!status.borrow().server_closed);
    status.borrow_mut().connect_error = None;
    status.borrow_mut().peer_pid = None;
    server.poll();
    assert!(!server.ready());
    status.borrow_mut().peer_pid = Some(PID);

    let subscribers: Vec<_> = (0..MAX_WAITERS).map(|_| client()).collect();
    server.poll();
    server.attach_ready(10);
    server.finish(10, true);
    server.poll();
    assert_eq!(status.borrow().outgoing, [OK]);
    assert!(subscribers[..subscribers.len() - 1]
        .iter()
        .all(|peer| peer.borrow().outgoing == [OK]));
    assert!(subscribers.last().unwrap().borrow().outgoing.is_empty());
    drop(server);
    drop(queued_pipe().unwrap());
    let errors = crate::trace_fixture::events(|| {
        assert!(matches!(
            Server::<MemPipe>::new_with(root, Ok(USER)),
            Err(message) if message == "无法创建 CodeAgent 刷新管道"
        ));
        assert!(matches!(
            Server::<MemPipe>::new_with(root, Ok("not-a-sid-session-41")),
            Err(message) if message == "无法配置 CodeAgent 刷新管道权限"
        ));
    });
    assert!(
        errors
            .iter()
            .any(|event| event.get("stage") == Some("security_descriptor")
                && event.get("error_code").is_some()),
        "权限初始化失败应给出可诊断的系统原因"
    );
}

#[test]
fn requester_never_writes_action_to_a_file_that_cannot_prove_server_identity() {
    let temp = tempfile::tempdir().unwrap();
    let decoy = temp.path().join("ordinary-file");
    std::fs::write(&decoy, b"unchanged").unwrap();
    let traces = crate::trace_fixture::events(|| {
        assert!(!request_opening(
            temp.path(),
            PID,
            &|| false,
            || Ok(USER),
            |_| <File as Pipe>::open(decoy.to_str().unwrap())
        ));
    });
    assert_eq!(std::fs::read(&decoy).unwrap(), b"unchanged");
    let guard = traces
        .iter()
        .find(|event| event.get("stage") == Some("server_identity"))
        .unwrap();
    assert_eq!(guard.get("target_pid"), Some("42"));
    assert!(guard.get("error_code").is_some());
    assert!(!traces
        .iter()
        .any(|event| event.get("event") == Some("refresh_pipe_request_sent")));
}

#[test]
fn second_command_and_failed_reply_close_only_the_offending_waiters() {
    let root = Path::new("server");
    let duplicate = client();
    let broken = client();
    let healthy = client();
    let mut server = Server::<MemPipe>::new_with(root, Ok(USER)).unwrap();
    server.poll();
    server.attach_ready(1);
    duplicate.borrow_mut().incoming.push_back(REQUEST);
    broken.borrow_mut().write_fails = true;
    server.finish(1, true);
    let traces = crate::trace_fixture::events(|| server.poll());
    assert!(duplicate.borrow().server_closed);
    assert!(broken.borrow().server_closed);
    assert_eq!(healthy.borrow().outgoing, [OK]);
    assert!(traces
        .iter()
        .any(|event| event.get("stage") == Some("invalid_request")));
    assert!(traces
        .iter()
        .any(|event| event.get("stage") == Some("write_reply")));
}
