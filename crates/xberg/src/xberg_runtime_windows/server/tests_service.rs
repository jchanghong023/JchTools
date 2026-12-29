use super::super::*;
use super::retire_idle;
use std::cell::Cell;
use std::io::Cursor;

const WAIT: Duration = Duration::from_secs(3);

struct MemoryBroker {
    root: PathBuf,
    incoming: mpsc::Receiver<MemoryConnection>,
    saturated: Cell<bool>,
    stopped_listening: Option<mpsc::Sender<()>>,
}

impl Drop for MemoryBroker {
    fn drop(&mut self) {
        if let Some(stopped) = self.stopped_listening.take() {
            let _ = stopped.send(());
        }
    }
}

impl BrokerEnvironment for MemoryBroker {
    type Pipe = MemoryConnection;

    fn state_dir(&self) -> Result<PathBuf, String> {
        Ok(self.root.clone())
    }

    fn identity(&self) -> Result<String, String> {
        Ok("isolated".into())
    }

    fn pipe_name(&self) -> Result<String, String> {
        Ok("memory-port".into())
    }

    fn allowed(&self) -> Result<(), String> {
        Ok(())
    }

    fn create(&self, _: &str) -> io::Result<MemoryConnection> {
        if self.saturated.replace(false) {
            return Err(io::Error::from_raw_os_error(231));
        }
        self.incoming
            .recv_timeout(WAIT)
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }

    fn connect(&self, _: &MemoryConnection) -> io::Result<()> {
        // 内存客户端在创建监听实例前已将连接放入队列。
        Err(io::Error::from_raw_os_error(ERROR_PIPE_CONNECTED as i32))
    }
}

struct MemoryConnection {
    input: Cursor<Vec<u8>>,
    entered: Option<mpsc::Sender<()>>,
    wait_for_read: Option<mpsc::Receiver<()>>,
    output: Vec<u8>,
    response: mpsc::Sender<Vec<u8>>,
    wait_for_drain: Option<mpsc::Receiver<()>>,
    gone: Arc<AtomicBool>,
    closed: mpsc::Sender<()>,
}

impl Drop for MemoryConnection {
    fn drop(&mut self) {
        let _ = self.closed.send(());
    }
}

impl Read for MemoryConnection {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
        }
        if let Some(gate) = self.wait_for_read.take() {
            gate.recv_timeout(WAIT)
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        }
        self.input.read(output)
    }
}

impl Write for MemoryConnection {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.output.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl BrokerPipe for MemoryConnection {
    type Deadline = ();

    fn deadline(&self) -> Result<(), String> {
        Ok(())
    }

    fn flush_delivery(&self) -> io::Result<()> {
        self.response
            .send(self.output.clone())
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        if let Some(gate) = &self.wait_for_drain {
            gate.recv_timeout(WAIT)
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        }
        Ok(())
    }

    fn maintenance_allowed(&self) -> bool {
        true
    }

    fn client_process(&self) -> Caller {
        Caller::Unconfirmed
    }

    fn client_gone(&self, _: &Caller) -> bool {
        self.gone.load(Ordering::Acquire)
    }
}

struct ClientLifetime(Arc<AtomicBool>);

impl Drop for ClientLifetime {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct MemoryClient {
    entered: mpsc::Receiver<()>,
    response: mpsc::Receiver<Vec<u8>>,
    begin: Option<mpsc::Sender<()>>,
    drain: Option<mpsc::Sender<()>>,
    gone: ClientLifetime,
    closed: mpsc::Receiver<()>,
}

impl MemoryClient {
    fn response(&self) -> Value {
        let bytes = self.response.recv_timeout(WAIT).expect("客户端应收到响应");
        assert_eq!(bytes.last(), Some(&b'\n'));
        serde_json::from_slice(&bytes).unwrap()
    }
}

fn queue_client(
    queue: &mpsc::Sender<MemoryConnection>,
    input: Vec<u8>,
    pause_read: bool,
    pause_drain: bool,
) -> MemoryClient {
    let (entered_tx, entered) = mpsc::channel();
    let (response_tx, response) = mpsc::channel();
    let (begin, wait_for_read) = mpsc::channel();
    let (drain, wait_for_drain) = mpsc::channel();
    let (closed, closing) = mpsc::channel();
    let gone = Arc::new(AtomicBool::new(false));
    queue
        .send(MemoryConnection {
            input: Cursor::new(input),
            entered: Some(entered_tx),
            wait_for_read: pause_read.then_some(wait_for_read),
            output: Vec::new(),
            response: response_tx,
            wait_for_drain: pause_drain.then_some(wait_for_drain),
            gone: Arc::clone(&gone),
            closed,
        })
        .unwrap();
    MemoryClient {
        entered,
        response,
        begin: pause_read.then_some(begin),
        drain: pause_drain.then_some(drain),
        gone: ClientLifetime(gone),
        closed: closing,
    }
}

fn request(id: &str, command: &str) -> Vec<u8> {
    let mut input = Vec::new();
    write_json(
        &mut input,
        &json!({
            "runtime_dir":"isolated-runtime",
            "request":{"id":id,"command":command,"target_id":"gone"}
        }),
    )
    .unwrap();
    input
}

#[test]
fn timed_out_host_rejects_late_first_pipe_and_releases_session() {
    let root = tempfile::tempdir().unwrap();
    let (queue, incoming) = mpsc::channel();
    let registration = OnceLock::new();
    let (stopped, stopped_listening) = mpsc::channel();
    let broker = MemoryBroker {
        root: root.path().to_owned(),
        incoming,
        saturated: Cell::new(false),
        stopped_listening: Some(stopped),
    };
    assert!(launch_host(&registration, Duration::ZERO, broker).is_err());
    let client = queue_client(&queue, request("late", "broker-state"), false, false);
    drop(queue);
    stopped_listening.recv_timeout(WAIT).unwrap();
    assert_eq!(
        client.entered.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert_eq!(ownership(registration.get()), Some(false));
    wait_for_stop(registration.get(), WAIT).unwrap();
}

#[test]
fn failed_listener_revokes_readiness_and_keeps_lock_through_pending_delivery() {
    let root = tempfile::tempdir().unwrap();
    let (queue, incoming) = mpsc::channel();
    let client = queue_client(&queue, request("status", "broker-state"), false, true);
    let registration = OnceLock::new();
    let (stopped, stopped_listening) = mpsc::channel();
    launch_host(
        &registration,
        WAIT,
        MemoryBroker {
            root: root.path().to_owned(),
            incoming,
            saturated: Cell::new(false),
            stopped_listening: Some(stopped),
        },
    )
    .unwrap();
    assert_eq!(client.response()["ok"], true);
    drop(queue);
    let host = registration.get().unwrap();
    let deadline = Instant::now() + WAIT;
    while ownership(Some(host)) == Some(true) && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(ownership(Some(host)), Some(false));
    assert!(wait_for_stop(Some(host), Duration::ZERO).is_err());
    let lock = File::open(root.path().join("xberg-isolated.lock")).unwrap();
    assert!(FileExt::try_lock_exclusive(&lock).is_err());
    client.drain.unwrap().send(()).unwrap();
    stopped_listening.recv_timeout(WAIT).unwrap();
    wait_for_stop(Some(host), Duration::ZERO).unwrap();
    FileExt::try_lock_exclusive(&lock).unwrap();
}

#[test]
fn hosted_listener_isolates_bad_clients_and_waits_for_stopping_response_to_drain() {
    let root = tempfile::tempdir().unwrap();
    let (queue, incoming) = mpsc::channel();
    let malformed = queue_client(&queue, b"{invalid}\n".to_vec(), false, false);
    let host = OnceLock::new();
    let (stopped, stopped_listening) = mpsc::channel();
    launch_host(
        &host,
        WAIT,
        MemoryBroker {
            root: root.path().to_owned(),
            incoming,
            saturated: Cell::new(true),
            stopped_listening: Some(stopped),
        },
    )
    .unwrap();
    let host = host.get().unwrap();
    assert_eq!(ownership(Some(host)), Some(true));
    assert_eq!(
        malformed.response.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );

    let contender = OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.path().join("xberg-isolated.lock"))
        .unwrap();
    assert!(FileExt::try_lock_exclusive(&contender).is_err());
    let stop = queue_client(&queue, request("s1", "broker-stop"), true, true);
    stop.entered.recv_timeout(WAIT).unwrap();
    assert!(
        !retire_idle(Some(host), || false),
        "仍未读完整的本地连接阻止宿主空闲退休"
    );
    assert!(!host.stopping.load(Ordering::Acquire));
    stop.begin.as_ref().unwrap().send(()).unwrap();
    assert_eq!(stop.response()["stopping"], true);
    assert!(wait_for_stop(Some(host), Duration::ZERO).is_err());

    let refused = queue_client(&queue, request("doc", "extract"), false, false).response();
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["error_kind"], "shared_runtime");
    assert!(refused["error"].as_str().unwrap().contains("后台正在退出"));
    let cancel = queue_client(&queue, request("cancel", "cancel"), false, false).response();
    assert_eq!(cancel["ok"], true);
    assert_eq!(cancel["accepted"], false);
    assert!(wait_for_stop(Some(host), Duration::ZERO).is_err());
    stop.drain.unwrap().send(()).unwrap();
    wait_for_stop(Some(host), WAIT).unwrap();
    drop(queue);
    stopped_listening.recv_timeout(WAIT).unwrap();
    FileExt::try_lock_exclusive(&contender).expect("监听结束后必须交还会话锁");
}

#[test]
fn explicit_leases_hold_the_host_until_the_last_client_leaves() {
    struct StopOnDrop<'a>(&'a OnceLock<Arc<HostedState>>);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            if let Some(host) = self.0.get() {
                host.stopping.store(true, Ordering::Release);
            }
        }
    }

    let root = tempfile::tempdir().unwrap();
    let (queue, incoming) = mpsc::channel();
    // MemoryBroker creates its first pipe from a queued connection, before
    // notifying the launcher that the listener is ready.
    let first = queue_client(&queue, request("one", "broker-lease"), false, false);
    let host = OnceLock::new();
    let _stop_on_drop = StopOnDrop(&host);
    let (stopped, stopped_listening) = mpsc::channel();
    launch_host(
        &host,
        WAIT,
        MemoryBroker {
            root: root.path().to_owned(),
            incoming,
            saturated: Cell::new(false),
            stopped_listening: Some(stopped),
        },
    )
    .unwrap();
    let host = host.get().unwrap();
    let second = queue_client(&queue, request("two", "broker-lease"), false, false);
    assert_eq!(first.response()["ok"], true);
    assert_eq!(second.response()["ok"], true);
    first.gone.0.store(true, Ordering::Release);
    first.closed.recv_timeout(WAIT).unwrap();
    assert!(!retire_idle_with(Some(host), || false, || panic!("另一个租约有效时不得抢占接管")));
    let maintenance = queue_client(&queue, request("update", "broker-update-stop"), false, false);
    assert_eq!(maintenance.response()["ok"], false);
    assert!(!host.stopping.load(Ordering::Acquire));
    // Explicit stop reserves the same gate, but cannot claim completion while
    // the surviving connection is alive.
    let stop = queue_client(&queue, request("stop", "broker-stop"), false, false);
    assert_eq!(stop.response()["stopping"], true);
    assert!(wait_for_stop(Some(host), Duration::ZERO).is_err());
    assert!(!retire_idle(Some(host), || false));
    let new = queue_client(&queue, request("late", "broker-lease"), false, false);
    assert_eq!(new.response()["ok"], false);
    second.gone.0.store(true, Ordering::Release);
    second.closed.recv_timeout(WAIT).unwrap();
    wait_for_stop(Some(host), WAIT).unwrap();
    drop(queue);
    stopped_listening.recv_timeout(WAIT).unwrap();
}

#[test]
fn standalone_exit_waits_for_client_delivery_and_returns_success_status() {
    let root = tempfile::tempdir().unwrap();
    let (queue, incoming) = mpsc::channel();
    let stop = queue_client(&queue, request("s1", "broker-stop"), false, true);
    let (exit, exited) = mpsc::channel();
    let broker = MemoryBroker {
        root: root.path().to_owned(),
        incoming,
        saturated: Cell::new(false),
        stopped_listening: None,
    };
    std::thread::scope(|scope| {
        let serving = scope.spawn(move || {
            serve_standalone(
                || {},
                || Ok(true),
                &broker,
                move |code| exit.send(code).unwrap(),
            )
        });
        assert_eq!(stop.response()["stopping"], true);
        assert_eq!(exited.try_recv(), Err(mpsc::TryRecvError::Empty));
        stop.drain.unwrap().send(()).unwrap();
        assert_eq!(exited.recv_timeout(WAIT).unwrap(), 0);
        drop(queue);
        assert!(serving
            .join()
            .unwrap()
            .unwrap_err()
            .contains("创建共享管道失败"));
    });
}

#[test]
fn standalone_does_not_enter_listener_when_registration_refuses_or_fails() {
    let root = tempfile::tempdir().unwrap();
    let (_queue, incoming) = mpsc::channel();
    let state = root.path().join("not-a-directory");
    File::create(&state).unwrap();
    let broker = MemoryBroker {
        root: state,
        incoming,
        saturated: Cell::new(false),
        stopped_listening: None,
    };
    serve_standalone(
        || {},
        || Ok(false),
        &broker,
        |_| panic!("重复运行不应通知退出"),
    )
    .unwrap();
    let error = serve_standalone(
        || {},
        || Err("注册失败".into()),
        &broker,
        |_| panic!("未注册不应通知退出"),
    )
    .unwrap_err();
    assert_eq!(error, "注册失败");
}
