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
    Arc::new(Runtime {
        config: RwLock::new(config.clone()),
        pool: Pool::new(Arc::clone(&ledger)),
        node: Arc::new(Node::new(id, Arc::clone(&ledger), config)),
        ledger,
        stopped: AtomicBool::new(false),
    })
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
) -> (WebSocket, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let server = listen_once(&listener, Arc::clone(rt), Arc::clone(stop), ip);
    let client = TcpStream::connect(address).unwrap();
    client.set_read_timeout(Some(LIMIT)).unwrap();
    client.set_write_timeout(Some(LIMIT)).unwrap();
    (
        websocket::client(client, &address.to_string(), login).unwrap(),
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
        serve_socket(rt, stop, socket, ip);
    })
}

#[test]
fn real_ws_automatically_reconnects_after_center_restart() {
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
    let node = thread::spawn(move || join(rt, node_stop, node_status, target));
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

fn start_node(
    ws: WebSocket,
    id: Uuid,
    model: Arc<Model>,
    active: Arc<AtomicBool>,
    receipts: Arc<Receipts>,
) -> JoinHandle<Result<IpOccupied, Fault>> {
    let (registered, ready) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        node_session(
            ws,
            &|_| Arc::clone(&model) as Arc<dyn Endpoint>,
            &|_| advert(id),
            &|| active.load(Relaxed),
            &|_| {
                let _ = registered.try_send(());
            },
            &receipts,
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
    assert!(matches!(
        protocol.expect(&|| false).unwrap(),
        ToNode::Heartbeat
    ));
    protocol
}

// CS-02：同 IP 反复注册不打断流；原代理退出后才可接管。
#[test]
fn occupied_ip_preserves_stream_and_allows_handover() {
    let root = tempfile::tempdir().unwrap();
    let rt = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let ip = "127.0.0.1";
    let (first, next) = (Uuid::new_v4(), Uuid::new_v4());
    let (client, server) = socket_pair(&rt, &stop, ip, "first");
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
        let (ws, worker) = socket_pair(&rt, &stop, ip, "denied");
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
    let (ws, server) = socket_pair(&rt, &stop, ip, "next");
    let current = register_raw(ws, next);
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
    let (ws, server) = socket_pair(&center, &stop, "127.0.0.1", "first");
    let owner = register_raw(ws, Uuid::new_v4());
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
    let (client, server) = socket_pair(&rt, &stop, "10.10.1.5", "演示007");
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
    let (new, newer_server) = socket_pair(&rt, &stop, "10.11.2.6", "");
    let mut current = register_raw(new, id);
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
    let mut not_ready = advert(id);
    not_ready.ready = false;
    current.send(ToCenter::Heartbeat(not_ready)).unwrap();
    assert!(matches!(
        current.expect(&|| false).unwrap(),
        ToNode::Heartbeat
    ));
    assert_eq!(rt.pool.available(MODEL), 0);
    current.send(ToCenter::Heartbeat(advert(id))).unwrap();
    assert!(matches!(
        current.expect(&|| false).unwrap(),
        ToNode::Heartbeat
    ));
    assert_eq!(rt.pool.available(MODEL), 1);

    // 旧节点未携带登录名，不能继续显示上个会话的用户。
    assert!(rt.pool.rows().1[0].login.is_empty());
    assert!(rt.ledger.snapshot(day()).unwrap().ranges[2].nodes[0]
        .login
        .is_empty());
    current.send(ToCenter::Leave).unwrap();
    assert!(matches!(
        current.expect::<ToNode>(&|| false),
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
    let (new, server) = socket_pair(&rt, &stop, "10.19.2.7", "demo002");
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
        serde_json::from_value::<ToCenter>(value).unwrap(),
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
