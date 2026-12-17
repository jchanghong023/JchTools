#![allow(clippy::unwrap_used)]

use super::super::{day, ledger::Ledger, node::Node, scheduler::Pool, Config, Sample};
use super::*;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::Path;
use std::sync::RwLock;
use std::thread::JoinHandle;

const MODEL: &str = "wire-test";
const LIMIT: Duration = Duration::from_secs(3);

fn runtime(root: &Path) -> Arc<Runtime> {
    configured_runtime(root, Uuid::new_v4(), Config::default())
}

fn configured_runtime(root: &Path, id: Uuid, config: Config) -> Arc<Runtime> {
    let ledger = Arc::new(Ledger::open(root).unwrap());
    let catalog = Arc::new(
        super::super::settings::center_catalog(
            &super::super::settings::open(root).unwrap(),
            &Config {
                models: vec![MODEL.into()],
                model: MODEL.into(),
                ..Config::default()
            },
        )
        .unwrap(),
    );
    let pool = Pool::new(Arc::clone(&ledger));
    pool.set_catalog(&catalog);
    Arc::new(Runtime {
        root: root.to_owned(),
        catalog: RwLock::new(catalog),
        config: RwLock::new(config.clone()),
        pool,
        node: Arc::new(Node::new(
            id,
            Arc::clone(&ledger),
            config,
            Intake::default(),
        )),
        ledger,
        stopped: AtomicBool::new(false),
        receipts: Arc::default(),
        local_publication: Mutex::default(),
    })
}

fn test_catalog(model: &str) -> Catalog {
    Catalog {
        serial: 1,
        models: vec![model.into()],
        model: model.into(),
        versions: HashMap::from([(model.into(), Uuid::new_v4())]),
    }
}

fn report(id: Uuid, catalog: &Catalog, revision: u64) -> Report {
    let mut advert = advert(id);
    advert.models.clone_from(&catalog.models);
    Report {
        advert,
        versions: catalog.versions.clone(),
        revision,
        proofs: catalog
            .models
            .iter()
            .map(|id| (id.clone(), revision))
            .collect(),
    }
}

fn advert(id: Uuid) -> Advert {
    Advert {
        id,
        models: vec![MODEL.into()],
        capacity: 2,
        old_load: 0,
        ready: true,
        limited: false,
        refreshing: false,
    }
}

fn socket_pair(
    rt: &Arc<Runtime>,
    stop: &Arc<AtomicBool>,
    ip: &'static str,
    login: &str,
    catalogs: bool,
) -> (WebSocket, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let server = listen_once(&listener, Arc::clone(rt), Arc::clone(stop), ip);
    let client = TcpStream::connect(address).unwrap();
    client.set_read_timeout(Some(LIMIT)).unwrap();
    client.set_write_timeout(Some(LIMIT)).unwrap();
    (
        websocket::client(client, &address.to_string(), login, catalogs).unwrap(),
        server,
    )
}

fn serve_socket(rt: Arc<Runtime>, stop: Arc<AtomicBool>, mut server: TcpStream, ip: &str) {
    let bytes = websocket::read_headers(&mut server, Instant::now() + LIMIT).unwrap();
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    assert!(request.parse(&bytes).unwrap().is_complete());
    assert_eq!(request.path, Some("/internal/nodes"));
    serve(rt, stop, server, request.headers, ip);
}

fn listen_once(
    listener: &TcpListener,
    rt: Arc<Runtime>,
    stop: Arc<AtomicBool>,
    ip: &'static str,
) -> JoinHandle<()> {
    let listener = listener.try_clone().unwrap();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    thread::spawn(move || {
        let mut socket = None;
        wait_for(|| {
            match listener.accept() {
                Ok((accepted, _)) => socket = Some(accepted),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
                Err(error) => panic!("回环中心接受连接失败：{error}"),
            }
            socket.is_some()
        });
        let socket = socket.unwrap();
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        socket.set_write_timeout(Some(LIMIT)).unwrap();
        tracing::dispatcher::with_default(&dispatch, || serve_socket(rt, stop, socket, ip));
    })
}

#[derive(Clone, Default)]
struct InfoTrace(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for InfoTrace {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        *meta.level() <= tracing::Level::INFO
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        tracing::span::Id::from_u64(NEXT.fetch_add(1, Relaxed))
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = write!(self.0, " {field}={value:?}");
            }
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        lock(&self.0).push(fields.0);
    }
}

#[test]
fn real_ws_automatically_reconnects_after_center_restart() {
    // tracing 的调用点缓存全进程共享，隔离其他 WS 测试在无订阅器线程上的首次注册。
    if std::env::var_os("JCHTOOLS_ISOLATED_WS_RECONNECT").is_none() {
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sharing::wire::tests::real_ws_automatically_reconnects_after_center_restart",
                "--nocapture"
            ])
            .env("JCHTOOLS_ISOLATED_WS_RECONNECT", "1")
            .status()
            .unwrap()
            .success());
        return;
    }
    let trace = InfoTrace::default();
    let dispatch = tracing::Dispatch::new(trace.clone());
    let _guard = tracing::dispatcher::set_default(&dispatch);
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = Config {
        sharing: true,
        ..Config::default()
    };
    let target = ("127.0.0.1", listener.local_addr().unwrap().port());

    let rt = configured_runtime(root.path(), Uuid::new_v4(), config);
    let status = Arc::new(Mutex::new(String::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let center = runtime(root.path());
    let server = listen_once(
        &listener,
        Arc::clone(&center),
        Arc::new(AtomicBool::new(false)),
        "10.21.4.8",
    );
    let (node_stop, node_status) = (Arc::clone(&stop), Arc::clone(&status));
    let node = thread::spawn(move || {
        tracing::dispatcher::with_default(&dispatch, || join(rt, node_stop, node_status, target));
    });
    wait_for(|| *lock(&status) == "已连接中心");

    center.stopped.store(true, Relaxed);
    server.join().unwrap();
    wait_for(|| lock(&status).contains("正在等待重连"));
    let center = runtime(root.path());
    let server = listen_once(
        &listener,
        Arc::clone(&center),
        Arc::new(AtomicBool::new(false)),
        "10.21.5.8",
    );
    wait_for(|| *lock(&status) == "已连接中心");
    let snapshot = center.ledger.snapshot(day()).unwrap();
    assert_eq!(snapshot.ranges[2].nodes[0].ip, "10.21.5.8");

    stop.store(true, Relaxed);
    node.join().unwrap();
    server.join().unwrap();
    assert_eq!(*lock(&status), "未共享");

    let lines = lock(&trace.0);
    assert!(
        lines
            .iter()
            .any(|line| line.contains("sharing_websocket_closed")
                && line.contains("role_stopped")
                && line.contains("generation=")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("sharing_node_reconnect_scheduled")
                && line.contains("retry_ms=")
                && line.contains("peer_disconnected")
                && line.contains("generation=")),
        "{lines:#?}"
    );
}

#[test]
fn ws_replays_unacknowledged_usage_after_sharing_is_reenabled() {
    let center_root = tempfile::tempdir().unwrap();
    let node_root = tempfile::tempdir().unwrap();
    let center = runtime(center_root.path());
    let id = Uuid::new_v4();
    let rt = configured_runtime(
        node_root.path(),
        id,
        Config {
            sharing: true,
            ..Config::default()
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let target = ("127.0.0.1", listener.local_addr().unwrap().port());
    let start = || {
        let stop = Arc::new(AtomicBool::new(false));
        let server = listen_once(
            &listener,
            Arc::clone(&center),
            Arc::new(AtomicBool::new(false)),
            "10.22.5.8",
        );
        let status = Arc::new(Mutex::new(String::new()));
        let (node_rt, node_stop, node_status) =
            (Arc::clone(&rt), Arc::clone(&stop), Arc::clone(&status));
        let node = thread::spawn(move || join(node_rt, node_stop, node_status, target));
        wait_for(|| *lock(&status) == "已连接中心");
        (stop, node, server)
    };
    let (stop, node, server) = start();
    let attempt = Uuid::new_v4();
    center.ledger.begin(attempt, id, "fake_01", day()).unwrap();
    center
        .ledger
        .finish(attempt, id, Sample::default())
        .unwrap();
    stop.store(true, Relaxed);
    node.join().unwrap();
    server.join().unwrap();

    // 模拟旧连接的业务在关闭共享后才交付用量；不可能由旧连接确认。
    let totals = Totals {
        input: 9,
        output: 11,
        total: 20,
    };
    rt.receipts.save(attempt, totals);
    let (stop, node, server) = start();
    wait_for(|| lock(&rt.receipts.0).is_empty());
    stop.store(true, Relaxed);
    node.join().unwrap();
    server.join().unwrap();
    let range = &center.ledger.snapshot(day()).unwrap().ranges[2];
    assert_eq!(range.employees[0].tokens, totals);
    assert_eq!(range.nodes[0].tokens, totals);
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !ready() {
        assert!(Instant::now() < deadline, "等待节点通道状态超时");
        thread::sleep(POLL);
    }
}

struct Model {
    attempted_chunks: AtomicUsize,
    cancelled: SyncSender<Uuid>,
}

impl Endpoint for Model {
    fn execute(
        &self,
        job: Job,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault> {
        if !emit(Event::Started) {
            return Err(Fault::Cancelled);
        }
        if job.body["mode"] == "slow" {
            for index in 0..20 {
                self.attempted_chunks.fetch_add(1, Relaxed);
                if cancel()
                    || !emit(Event::Chunk(
                        json!({"choices":[{"index":0,"delta":{"content":index.to_string()}}]}),
                    ))
                {
                    self.cancelled.send(job.attempt).unwrap();
                    return Err(Fault::Cancelled);
                }
            }
        } else if !emit(Event::Chunk(
            json!({"choices":[{"index":0,"delta":{"content":job.body["echo"]}}]}),
        )) {
            return Err(Fault::Cancelled);
        }
        let totals = Totals {
            input: 3,
            output: 4,
            total: 7,
        };
        if !emit(Event::Usage(totals))
            || !emit(Event::Finished(
                Sample {
                    success: true,
                    ..Sample::default()
                },
                None,
            ))
        {
            return Err(Fault::Cancelled);
        }
        Ok(())
    }
}

#[test]
fn app_exit_rejects_new_node_dispatch_without_cancelling_admitted_work() {
    use jchtools_foundation::app_exit::Phase;

    let intake = Intake::default();
    let endpoint: Arc<dyn Endpoint> = Arc::new(Model {
        attempted_chunks: AtomicUsize::new(0),
        cancelled: mpsc::sync_channel(1).0,
    });
    let job = |attempt| {
        ToNode::Dispatch(Job {
            request: Uuid::new_v4(),
            proof: 1,
            attempt,
            day: day(),
            body: json!({"model":MODEL,"echo":"completed"}),
            retry: false,
            remaining_ms: 3_000,
        })
    };
    let mut calls = LocalCalls::default();
    let receipts = Arc::default();
    let attempt = Uuid::new_v4();
    assert!(calls
        .receive(job(attempt), &endpoint, &receipts, &intake)
        .unwrap()
        .is_none());
    let mut message = None;
    wait_for(|| {
        message = calls.reply();
        message.is_some()
    });
    assert!(matches!(
        message,
        Some(ToCenter::Reply {
            event: Event::Started,
            ..
        })
    ));
    assert_eq!(intake.phase(Phase::Prepare), ["模型共享节点执行或验证"]);
    let denied = Uuid::new_v4();
    assert!(matches!(
        calls
            .receive(job(denied), &endpoint, &receipts, &intake)
            .unwrap(),
        Some(ToCenter::Rejected { attempt, fault: Fault::Offline }) if attempt == denied
    ));

    calls
        .receive(
            ToNode::Credit { attempt, count: 1 },
            &endpoint,
            &receipts,
            &intake,
        )
        .unwrap();
    wait_for(|| {
        matches!(
            calls.reply(),
            Some(ToCenter::Reply {
                event: Event::Finished(_, None),
                ..
            })
        )
    });
    let _ = intake.phase(Phase::Cancel);
    assert!(calls
        .receive(job(Uuid::new_v4()), &endpoint, &receipts, &intake)
        .unwrap()
        .is_none());
}

fn start_node(
    ws: WebSocket,
    id: Uuid,
    model: Arc<Model>,
    active: Arc<AtomicBool>,
    receipts: Arc<Receipts>,
) -> JoinHandle<Result<IpOccupied, Fault>> {
    let (registered, ready) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let catalog = std::cell::RefCell::new(Arc::new(Catalog::default()));
        node_session(
            (ws, &Link::new("registration")),
            &|_| Arc::clone(&model) as Arc<dyn Endpoint>,
            &|_| report(id, &catalog.borrow(), 1),
            &|next| {
                catalog.replace(next);
                Ok(())
            },
            &|| active.load(Relaxed),
            &|_| {
                let _ = registered.try_send(());
            },
            (&receipts, &Intake::default()),
        )
    });
    ready.recv_timeout(LIMIT).unwrap();
    worker
}

fn register_raw(ws: WebSocket, id: Uuid) -> Protocol {
    let mut protocol = Protocol::new(ws);
    protocol.send(ToCenter::Register(advert(id))).unwrap();
    assert!(matches!(
        protocol.expect(&|| false).unwrap(),
        ToNode::Registered
    ));
    protocol
}

fn expect_catalog(protocol: &mut Protocol) -> Catalog {
    let ToNode::Catalog(catalog) = protocol.expect(&|| false).unwrap() else {
        panic!("中心未下发目录");
    };
    catalog.into_owned()
}

fn publish(protocol: &mut Protocol, report: &Report) {
    protocol
        .send(ToCenter::Report(Cow::Borrowed(report)))
        .unwrap();
    heartbeat_ack(protocol);
}

fn heartbeat_ack(protocol: &mut Protocol) {
    assert!(matches!(
        protocol.expect(&|| false).unwrap(),
        ToNode::Heartbeat
    ));
}

// CS-02：旧代理可以在线，但本地自建列表和重复心跳均不能取得资格。
#[test]
fn legacy_ws_advert_does_not_qualify_for_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let rt = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let id = Uuid::new_v4();
    let (ws, server) = socket_pair(&rt, &stop, "127.0.0.1", "legacy", false);
    let mut protocol = register_raw(ws, id);
    heartbeat_ack(&mut protocol);
    protocol.send(ToCenter::Heartbeat(advert(id))).unwrap();
    heartbeat_ack(&mut protocol);
    let rows = rt.pool.rows().1;
    assert!(rows[0].online);
    assert_eq!(rt.pool.available(MODEL), 0);
    drop(protocol);
    server.join().unwrap();
}

#[test]
fn catalog_push_keeps_unchanged_models_and_ignores_late_qualification() {
    let root = tempfile::tempdir().unwrap();
    let rt = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let id = Uuid::new_v4();
    let (ws, server) = socket_pair(&rt, &stop, "127.0.0.1", "", true);
    let mut protocol = register_raw(ws, id);
    let original = expect_catalog(&mut protocol);
    assert_eq!(original, *rt.catalog());
    assert_eq!(rt.pool.available(MODEL), 0);

    let mut unrelated = original.clone();
    unrelated.models.push("off-catalog".into());
    unrelated
        .versions
        .insert("off-catalog".into(), Uuid::new_v4());
    publish(&mut protocol, &report(id, &unrelated, 1));
    assert_eq!(rt.pool.available(MODEL), 1);
    assert_eq!(rt.pool.available("off-catalog"), 0);

    let added = "second-model";
    let mut expanded = original.clone();
    expanded.models.push(added.into());
    expanded.versions.insert(added.into(), Uuid::new_v4());
    expanded.model = added.into();
    rt.pool.set_catalog(&expanded);
    *rt.catalog.write().unwrap() = Arc::new(expanded.clone());
    assert_eq!(expect_catalog(&mut protocol), expanded);
    assert_eq!(rt.pool.available(MODEL), 1);
    assert_eq!(rt.pool.available(added), 0);

    let mut qualified = report(id, &expanded, 2);
    qualified.proofs.insert(MODEL.into(), 1);
    publish(&mut protocol, &qualified);
    assert_eq!(rt.pool.available(added), 1);

    let mut removed = expanded.clone();
    removed.models.retain(|model| model != MODEL);
    removed.versions.remove(MODEL);
    rt.pool.set_catalog(&removed);
    *rt.catalog.write().unwrap() = Arc::new(removed.clone());
    assert_eq!(expect_catalog(&mut protocol), removed);
    assert_eq!(rt.pool.available(MODEL), 0);

    let mut restored = expanded;
    restored.versions.insert(MODEL.into(), Uuid::new_v4());
    rt.pool.set_catalog(&restored);
    *rt.catalog.write().unwrap() = Arc::new(restored.clone());
    assert_eq!(expect_catalog(&mut protocol), restored);
    qualified.revision = 3;
    publish(&mut protocol, &qualified);
    assert_eq!(rt.pool.available(MODEL), 0);
    assert_eq!(rt.pool.available(added), 1);

    let mut fresh = report(id, &restored, 4);
    fresh.proofs.insert(added.into(), 2);
    publish(&mut protocol, &fresh);
    assert_eq!(rt.pool.available(MODEL), 1);

    let mut revoked = report(id, &removed, 5);
    revoked.proofs.insert(added.into(), 2);
    publish(&mut protocol, &revoked);
    publish(&mut protocol, &fresh);
    assert_eq!(rt.pool.available(MODEL), 0);
    assert_eq!(rt.pool.available(added), 1);
    drop(protocol);
    server.join().unwrap();
}

#[test]
fn upgraded_node_does_not_advertise_cached_models_to_legacy_center() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let catalog = test_catalog(MODEL);
    let id = Uuid::new_v4();
    let node = thread::spawn(move || {
        let client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(LIMIT)).unwrap();
        let ws = websocket::client(client, &addr.to_string(), "", true).unwrap();
        node_session(
            (ws, &Link::new("registration")),
            &|_| Arc::new(RemoteEndpoint::default()),
            &|_| report(id, &catalog, 1),
            &|_| panic!("旧中心不能下发目录"),
            &|| true,
            &|_| (),
            (&Arc::default(), &Intake::default()),
        )
    });
    let (mut server, _) = listener.accept().unwrap();
    server.set_read_timeout(Some(LIMIT)).unwrap();
    let bytes = websocket::read_headers(&mut server, Instant::now() + LIMIT).unwrap();
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    assert!(request.parse(&bytes).unwrap().is_complete());
    // 旧中心忽略新扩展头，不在 101 响应中确认此版本。
    let headers = request
        .headers
        .iter()
        .copied()
        .filter(|header| !header.name.eq_ignore_ascii_case("X-Node-Model-Catalog"))
        .collect::<Vec<_>>();
    let mut session = Protocol::new(websocket::server(server, &headers).unwrap());
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Register(advert) if advert.id == id && advert.models.is_empty()
    ));
    session.send(ToNode::Registered).unwrap();
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Heartbeat(advert) if advert.id == id && advert.models.is_empty()
    ));
    drop(session);
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));
}

#[test]
fn node_publishes_revocation_before_rejected_completion() {
    struct Rejecting(AtomicBool);
    impl Endpoint for Rejecting {
        fn execute(
            &self,
            _: Job,
            emit: &mut dyn FnMut(Event) -> bool,
            _: &dyn Fn() -> bool,
        ) -> Result<(), Fault> {
            assert!(emit(Event::Started));
            self.0.store(true, Relaxed);
            assert!(emit(Event::Finished(
                Sample::default(),
                Some(Fault::UnknownModel)
            )));
            Ok(())
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let id = Uuid::new_v4();
    let catalog = test_catalog(MODEL);
    let endpoint = Arc::new(Rejecting(AtomicBool::new(false)));
    let node = thread::spawn(move || {
        let client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(LIMIT)).unwrap();
        let ws = websocket::client(client, &addr.to_string(), "", true).unwrap();
        let confirmed = std::cell::RefCell::new(Arc::new(Catalog::default()));
        node_session(
            (ws, &Link::new("registration")),
            &|_| Arc::clone(&endpoint) as Arc<dyn Endpoint>,
            &|_| {
                if endpoint.0.load(Relaxed) {
                    report(id, &Catalog::default(), 2)
                } else {
                    report(id, &confirmed.borrow(), 1)
                }
            },
            &|catalog| {
                confirmed.replace(catalog);
                Ok(())
            },
            &|| true,
            &|_| (),
            (&Arc::default(), &Intake::default()),
        )
    });
    let (mut server, _) = listener.accept().unwrap();
    server.set_read_timeout(Some(LIMIT)).unwrap();
    let bytes = websocket::read_headers(&mut server, Instant::now() + LIMIT).unwrap();
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    assert!(request.parse(&bytes).unwrap().is_complete());
    let mut session = Protocol::new(websocket::server(server, request.headers).unwrap());
    let ToCenter::Register(initial) = session.expect(&|| false).unwrap() else {
        panic!("节点未注册");
    };
    assert!(initial.models.is_empty());
    session.send(ToNode::Registered).unwrap();
    wait_for(|| {
        session.flush().unwrap();
        session.ws.ready()
    });
    session
        .send(ToNode::Catalog(Cow::Borrowed(&catalog)))
        .unwrap();
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Report(report) if report.advert.models == [MODEL]
    ));
    let attempt = Uuid::new_v4();
    session
        .send(ToNode::Dispatch(Job {
            request: Uuid::new_v4(),
            proof: 1,
            attempt,
            day: day(),
            body: json!({"model":MODEL}),
            retry: false,
            remaining_ms: 1_000,
        }))
        .unwrap();
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Reply {
            event: Event::Started,
            ..
        }
    ));
    session.send(ToNode::Credit { attempt, count: 1 }).unwrap();
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Report(report) if report.advert.models.is_empty() && report.revision == 2
    ));
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Reply {
            event: Event::Finished(_, Some(Fault::UnknownModel)),
            ..
        }
    ));
    drop(session);
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));
}

// CS-02：同 IP 反复注册不打断流；原代理退出后才可接管。
#[test]
fn occupied_ip_preserves_stream_and_allows_handover() {
    let root = tempfile::tempdir().unwrap();
    let rt = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let ip = "127.0.0.1";
    let (first, next) = (Uuid::new_v4(), Uuid::new_v4());
    let (client, server) = socket_pair(&rt, &stop, ip, "first", true);
    let active = Arc::new(AtomicBool::new(true));
    let node = start_node(
        client,
        first,
        Arc::new(Model {
            attempted_chunks: AtomicUsize::new(0),
            cancelled: mpsc::sync_channel(1).0,
        }),
        Arc::clone(&active),
        Arc::default(),
    );
    let rejected = |id| {
        let (ws, worker) = socket_pair(&rt, &stop, ip, "denied", true);
        let mut protocol = Protocol::new(ws);
        protocol.send(ToCenter::Register(advert(id))).unwrap();
        assert!(matches!(
            protocol.expect(&|| false).unwrap(),
            ToNode::IpOccupied
        ));
        worker.join().unwrap();
    };
    let mut count = 0;
    rt.pool
        .dispatch(
            "111111",
            Uuid::new_v4(),
            &json!({"model":MODEL,"stream":true,"mode":"slow"}),
            Instant::now() + LIMIT,
            &mut |chunk| {
                if count == 0 {
                    for id in [first, next, next] {
                        rejected(id);
                    }
                }
                assert_eq!(chunk["choices"][0]["delta"]["content"], count.to_string());
                count += 1;
                true
            },
            &|| false,
        )
        .unwrap();
    assert_eq!(count, 20);
    let snapshot = rt.ledger.snapshot(day()).unwrap();
    assert_eq!(snapshot.ranges[2].nodes.len(), 1);
    assert_eq!(snapshot.ranges[2].nodes[0].login, "first");
    active.store(false, Relaxed);
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));
    server.join().unwrap();
    let (ws, server) = socket_pair(&rt, &stop, ip, "next", true);
    let mut current = register_raw(ws, next);
    let catalog = expect_catalog(&mut current);
    publish(&mut current, &report(next, &catalog, 1));
    rejected(first);
    assert_eq!(rt.pool.rows().1[0].login, "next");
    assert_eq!(rt.pool.available(MODEL), 1);
    drop(current);
    server.join().unwrap();
}

// CS-02：真正的节点连接收到占用原因后，关闭共享不用等退避结束。
#[test]
fn occupied_join_stops_during_backoff() {
    let root = tempfile::tempdir().unwrap();
    let center = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let (ws, server) = socket_pair(&center, &stop, "127.0.0.1", "first", false);
    let mut owner = register_raw(ws, Uuid::new_v4());
    heartbeat_ack(&mut owner);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let target = ("127.0.0.1", listener.local_addr().unwrap().port());
    let denied = listen_once(&listener, center, Arc::clone(&stop), "127.0.0.1");
    let status = Arc::new(Mutex::new(String::new()));
    let (flag, state) = (Arc::clone(&stop), Arc::clone(&status));
    let rt = configured_runtime(
        root.path(),
        Uuid::new_v4(),
        Config {
            sharing: true,
            ..Config::default()
        },
    );
    let node = thread::spawn(move || join(rt, flag, state, target));
    wait_for(|| lock(&status).contains("当前 IP 已有共享节点在线"));
    denied.join().unwrap();
    stop.store(true, Relaxed);
    wait_for(|| node.is_finished());
    node.join().unwrap();
    assert_eq!(*lock(&status), "未共享");
    drop(owner);
    server.join().unwrap();
}

// CS-02、CS-03、CS-05、CS-07、CS-08、CS-13：真实回环 WS，仅替换模型执行。
#[test]
fn real_ws_backpressure_cancel_and_rejoin() {
    let root = tempfile::tempdir().unwrap();
    let rt = runtime(root.path());
    let id = Uuid::new_v4();
    let stop = Arc::new(AtomicBool::new(false));
    let (client, server) = socket_pair(&rt, &stop, "10.10.1.5", "演示007", true);
    let (cancelled, cancelled_rx) = mpsc::sync_channel(1);
    let model = Arc::new(Model {
        attempted_chunks: AtomicUsize::new(0),
        cancelled,
    });
    let active = Arc::new(AtomicBool::new(true));
    let receipts = Arc::new(Receipts::default());
    let node = start_node(
        client,
        id,
        Arc::clone(&model),
        Arc::clone(&active),
        Arc::clone(&receipts),
    );
    assert_eq!(rt.pool.available(MODEL), 1);

    assert_eq!(rt.pool.rows().1[0].login, "演示007");
    assert_eq!(
        rt.ledger.snapshot(day()).unwrap().ranges[2].nodes[0].login,
        "演示007"
    );
    let (blocked_tx, blocked_rx) = mpsc::sync_channel(1);
    let (unblock_tx, unblock_rx) = mpsc::sync_channel(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let (slow_rt, slow_cancel) = (Arc::clone(&rt), Arc::clone(&cancel));
    let slow = thread::spawn(move || {
        let body = json!({"model":MODEL,"stream":true,"mode":"slow"});
        slow_rt.pool.dispatch(
            "111111",
            Uuid::new_v4(),
            &body,
            Instant::now() + LIMIT,
            &mut |chunk| {
                assert_eq!(chunk["choices"][0]["delta"]["content"], "0");
                blocked_tx.send(()).unwrap();
                unblock_rx.recv_timeout(LIMIT).unwrap();
                false
            },
            &|| slow_cancel.load(Relaxed),
        )
    });
    blocked_rx.recv_timeout(LIMIT).unwrap();
    wait_for(|| model.attempted_chunks.load(Relaxed) > WINDOW);

    // 大于 65535 字节的请求和回包走 WS 扩展长度，慢流不妨碍另一路完成。
    let text = "测".repeat(24_000);
    let body = json!({"model":MODEL,"stream":true,"echo":text});
    let mut reply = Value::Null;
    assert_eq!(
        rt.pool.dispatch(
            "222222",
            Uuid::new_v4(),
            &body,
            Instant::now() + LIMIT,
            &mut |chunk| {
                reply = chunk;
                true
            },
            &|| false
        ),
        Ok(())
    );
    assert_eq!(reply["choices"][0]["delta"]["content"], body["echo"]);
    assert_eq!(model.attempted_chunks.load(Relaxed), WINDOW + 1);
    cancel.store(true, Relaxed);
    unblock_tx.send(()).unwrap();
    assert_eq!(slow.join().unwrap(), Err(Fault::Cancelled));
    let cancelled_attempt = cancelled_rx.recv_timeout(LIMIT).unwrap();

    // 同 UUID 的新连接替换旧连接；旧代次断开及迟到的尝试不会撤销新注册。
    let (new, newer_server) = socket_pair(&rt, &stop, "10.11.2.6", "", true);
    let mut current = register_raw(new, id);
    let catalog = expect_catalog(&mut current);
    let qualified = report(id, &catalog, 1);
    publish(&mut current, &qualified);
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));
    server.join().unwrap();
    assert_eq!(rt.pool.available(MODEL), 1);
    current
        .send(ToCenter::Reply {
            attempt: cancelled_attempt,
            gateway: None,
            event: Event::Finished(Sample::default(), None),
        })
        .unwrap();
    wait_for(|| {
        current.flush().unwrap();
        current.ws.ready()
    });
    let mut not_ready = qualified.clone();
    not_ready.advert.ready = false;
    publish(&mut current, &not_ready);
    assert_eq!(rt.pool.available(MODEL), 0);
    publish(&mut current, &qualified);
    assert_eq!(rt.pool.available(MODEL), 1);

    // 旧节点未携带登录名，不能继续显示上个会话的用户。
    assert!(rt.pool.rows().1[0].login.is_empty());
    assert!(rt.ledger.snapshot(day()).unwrap().ranges[2].nodes[0]
        .login
        .is_empty());
    current.send(ToCenter::Leave).unwrap();
    assert!(matches!(
        current.expect::<ToNode<'static>>(&|| false),
        Err(Fault::Offline)
    ));
    newer_server.join().unwrap();
    assert_eq!(rt.pool.available(MODEL), 0);

    // 重启后由注册恢复在线状态；新代次补报中心已确认的旧尝试，同一报告只结算一次。
    let late = Uuid::new_v4();
    rt.ledger.begin(late, id, "333333", day()).unwrap();
    rt.ledger.finish(late, id, Sample::default()).unwrap();
    let rt = runtime(root.path());
    let late_usage = Totals {
        input: 9,
        output: 11,
        total: 20,
    };
    receipts.save(late, late_usage);
    let (new, server) = socket_pair(&rt, &stop, "10.19.2.7", "demo002", true);
    let node = start_node(
        new,
        id,
        Arc::clone(&model),
        Arc::clone(&active),
        Arc::clone(&receipts),
    );
    wait_for(|| lock(&receipts.0).iter().all(|entry| entry.attempt != late));
    receipts.save(late, late_usage);
    wait_for(|| lock(&receipts.0).iter().all(|entry| entry.attempt != late));
    let stats = rt.ledger.snapshot(day()).unwrap();
    let employees = &stats.ranges[2].employees;
    assert_eq!(
        employees
            .iter()
            .find(|row| row.id == "333333")
            .unwrap()
            .tokens,
        late_usage
    );
    assert_eq!(stats.ranges[2].nodes[0].tokens.total, 27);
    assert_eq!(stats.ranges[2].nodes[0].ip, "10.19.2.7");
    assert_eq!(stats.ranges[2].nodes[0].login, "demo002");
    assert!(employees.iter().all(|row| row.login.is_empty()));
    active.store(false, Relaxed);
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));
    server.join().unwrap();
    assert_eq!(rt.pool.available(MODEL), 0);
    let offline = &rt.pool.rows().1[0];
    assert!(!offline.online);
    assert_eq!(offline.login, "demo002");
}

#[test]
fn gateway_detail_is_optional_for_older_centers_and_nodes() {
    let message = ToCenter::reply(
        Uuid::nil(),
        Event::Finished(
            Sample::default(),
            Some(Fault::Gateway(transport::ConnectFault::UnknownIssuer)),
        ),
    );
    let mut value = serde_json::to_value(message).unwrap();
    assert_eq!(value["data"]["gateway"], "UnknownIssuer");
    value["data"].as_object_mut().unwrap().remove("gateway");
    assert!(matches!(
        serde_json::from_value::<ToCenter<'static>>(value).unwrap(),
        ToCenter::Reply {
            event: Event::Finished(_, Some(Fault::Offline)),
            gateway: None,
            ..
        }
    ));
}

// CS-08 / CS-16：扩展头是非可信的展示信息，不得污染表格或影响旧节点注册。
#[test]
fn node_login_header_rejects_invalid_names_and_duplicate_headers() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    fn field(value: &[u8]) -> httparse::Header<'_> {
        httparse::Header {
            name: "x-node-windows-login",
            value,
        }
    }
    assert!(websocket::read_login(&[]).is_empty());
    assert!(websocket::read_login(&[field(b"%%%")]).is_empty());
    for name in [
        "line\nbreak",
        "DOMAIN\\demo",
        "demo@example.org",
        "\u{202e}spoof",
        &"a".repeat(257),
    ] {
        let encoded = STANDARD.encode(name);
        assert!(websocket::read_login(&[field(encoded.as_bytes())]).is_empty());
    }
    let encoded = STANDARD.encode("demo123");
    let header = field(encoded.as_bytes());
    assert_eq!(websocket::read_login(&[header]), "demo123");
    assert!(websocket::read_login(&[header, header]).is_empty());
}
