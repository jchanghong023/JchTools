#![allow(clippy::unwrap_used)]

use super::super::gateway::ClientResponse;
use super::super::test_stream::MemStream;
use super::super::{day, ledger::Ledger, node::Node, scheduler::Pool, Config, Sample};
use super::*;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::sync::RwLock;
use std::thread::JoinHandle;

const MODEL: &str = "wire-test";
const LIMIT: Duration = Duration::from_secs(3);

fn test_job(attempt: Uuid, remaining_ms: u64) -> Job {
    Job {
        request: Uuid::new_v4(),
        proof: 1,
        attempt,
        day: day(),
        body: json!({"model":MODEL}),
        retry: false,
        remaining_ms,
    }
}

#[test]
fn remote_allows_one_date_correction_before_output_without_repeating_start() {
    let endpoint = RemoteEndpoint::default();
    let attempt = Uuid::new_v4();
    let received = endpoint.submit(test_job(attempt, 1000)).unwrap();
    assert!(matches!(endpoint.next_command(), Some(ToNode::Dispatch(_))));
    for day in [20_261_231, 20_261_231, 20_270_101, 20_270_102] {
        endpoint.reply(attempt, Ok(Event::StartedOn(day))).unwrap();
    }
    assert!(matches!(received.try_recv(), Ok(Ok(Event::StartedOn(20_261_231)))));
    assert!(matches!(received.try_recv(), Ok(Ok(Event::StartedOn(20_270_101)))));
    assert_eq!(received.try_recv().err(), Some(TryRecvError::Empty));
}

#[test]
fn remote_calls_are_bounded_and_replies_respect_start_and_credit() {
    let endpoint = RemoteEndpoint::default();
    let cancelled = Uuid::new_v4();
    let removed = endpoint.submit(test_job(cancelled, 1000)).unwrap();
    let live = Uuid::new_v4();
    let received = endpoint.submit(test_job(live, 1000)).unwrap();
    endpoint.cancel(cancelled);
    assert_eq!(removed.try_recv().err(), Some(TryRecvError::Disconnected));
    assert!(matches!(endpoint.next_command(), Some(ToNode::Dispatch(job)) if job.attempt == live));

    assert_eq!(endpoint.reply(live, Ok(Event::Refreshing)), Err(Fault::Broken));
    endpoint.reply(live, Ok(Event::Started)).unwrap();
    endpoint.reply(live, Ok(Event::Started)).unwrap();
    assert_eq!(endpoint.reply(live, Err(Fault::Offline)), Err(Fault::Broken));
    for _ in 1..WINDOW {
        endpoint.reply(live, Ok(Event::Chunk(json!({})))).unwrap();
    }
    assert_eq!(endpoint.reply(live, Ok(Event::Chunk(json!({})))), Err(Fault::Broken));
    assert!(matches!(received.try_recv(), Ok(Ok(Event::Started))));
    for _ in 1..WINDOW {
        assert!(matches!(received.try_recv(), Ok(Ok(Event::Chunk(_)))));
    }
    assert_eq!(received.try_recv().err(), Some(TryRecvError::Empty));
    endpoint.cancel(live);
    assert!(matches!(endpoint.next_command(), Some(ToNode::Cancel(id)) if id == live));
    assert_eq!(received.try_recv().err(), Some(TryRecvError::Disconnected));

    let pending: Vec<_> = (0..MAX_CALLS)
        .map(|_| endpoint.submit(test_job(Uuid::new_v4(), 1000)).unwrap())
        .collect();
    assert_eq!(endpoint.submit(test_job(Uuid::new_v4(), 1000)).err(), Some(Fault::Busy));
    endpoint.close();
    assert_eq!(endpoint.submit(test_job(Uuid::new_v4(), 1000)).err(), Some(Fault::Offline));
    assert!(pending.iter().all(|reply| reply.try_recv().err() == Some(TryRecvError::Disconnected)));
}

#[test]
fn node_distinguishes_preflight_failure_after_start_failure_and_missing_terminal_event() {
    struct FailingCall;

    impl Endpoint for FailingCall {
        fn execute(
            &self,
            job: Job,
            emit: &mut dyn FnMut(Event) -> bool,
            _: &dyn Fn() -> bool,
        ) -> Result<(), Fault> {
            match job.body["behavior"].as_str().unwrap() {
                "preflight" => Err(Fault::NoCredential),
                "after_start" => {
                    if !emit(Event::Started) {
                        return Err(Fault::Cancelled);
                    }
                    Err(Fault::Gateway(transport::ConnectFault::UnknownIssuer))
                }
                "no_terminal" => Ok(()),
                behavior => panic!("unexpected mode: {behavior}"),
            }
        }
    }

    fn next(calls: &mut LocalCalls) -> ToCenter<'static> {
        let mut reply = None;
        wait_for(|| {
            reply = calls.reply();
            reply.is_some()
        });
        reply.unwrap()
    }

    let endpoint: Arc<dyn Endpoint> = Arc::new(FailingCall);
    let mut calls = LocalCalls::default();
    let intake = Intake::default();
    let receipts = Arc::default();
    let dispatch = |calls: &mut LocalCalls, mode| {
        let attempt = Uuid::new_v4();
        let mut job = test_job(attempt, 3000);
        job.body["behavior"] = json!(mode);
        assert!(calls.receive(ToNode::Dispatch(job), &endpoint, &receipts, &intake).unwrap().is_none());
        attempt
    };
    let before = dispatch(&mut calls, "preflight");
    assert!(matches!(next(&mut calls), ToCenter::Rejected { attempt, fault: Fault::NoCredential } if attempt == before));

    let after = dispatch(&mut calls, "after_start");
    assert!(matches!(next(&mut calls), ToCenter::Reply { attempt, event: Event::Started, .. } if attempt == after));
    calls.receive(ToNode::Credit { attempt: after, count: 1 }, &endpoint, &receipts, &intake).unwrap();
    assert!(matches!(
        next(&mut calls),
        ToCenter::Reply {
            attempt,
            event: Event::Finished(_, Some(Fault::Offline)),
            gateway: Some(transport::ConnectFault::UnknownIssuer),
            ..
        } if attempt == after
    ));

    let vanished = dispatch(&mut calls, "no_terminal");
    assert!(matches!(next(&mut calls), ToCenter::Reply { attempt, event: Event::Finished(_, Some(Fault::Timeout)), .. } if attempt == vanished));
    let active = dispatch(&mut calls, "after_start");
    assert!(matches!(next(&mut calls), ToCenter::Reply { attempt, event: Event::Started, .. } if attempt == active));
    assert_eq!(
        calls.receive(ToNode::Credit { attempt: active, count: WINDOW }, &endpoint, &receipts, &intake).err(),
        Some(Fault::Broken)
    );
}

#[test]
fn downstream_cancellation_drops_buffered_text_without_losing_usage() {
    let endpoint = Arc::new(RemoteEndpoint::default());
    let attempt = Uuid::new_v4();
    let (started, receive_started) = mpsc::sync_channel(1);
    let (release, wait_release) = mpsc::sync_channel(1);
    let totals = Totals { input: 2, output: 3, total: 5 };
    let worker = thread::spawn({
        let endpoint = Arc::clone(&endpoint);
        move || {
            let mut usage = None;
            let result = endpoint.execute(
                test_job(attempt, 1000),
                &mut |event| match event {
                    Event::Started => {
                        started.send(()).unwrap();
                        wait_release.recv_timeout(LIMIT).unwrap();
                        false
                    }
                    Event::Usage(tokens) => {
                        usage = Some(tokens);
                        true
                    }
                    _ => panic!("cancelled call emitted a buffered response"),
                },
                &|| false,
            );
            (result, usage)
        }
    });
    wait_for(|| matches!(endpoint.next_command(), Some(ToNode::Dispatch(job)) if job.attempt == attempt));
    endpoint.reply(attempt, Ok(Event::Started)).unwrap();
    receive_started.recv_timeout(LIMIT).unwrap();
    endpoint.reply(attempt, Ok(Event::Chunk(json!({"buffered":true})))).unwrap();
    endpoint.reply(attempt, Ok(Event::Usage(totals))).unwrap();
    release.send(()).unwrap();
    assert_eq!(worker.join().unwrap(), (Err(Fault::Cancelled), Some(totals)));
    assert!(matches!(endpoint.next_command(), Some(ToNode::Cancel(id)) if id == attempt));
}

impl Default for Receipts {
    fn default() -> Self {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        Self(Mutex::new(Pending::read(db, true).unwrap()))
    }
}

#[test]
fn usage_receipts_retry_only_when_due_until_acknowledged() {
    let receipts = Receipts::default();
    let oldest = Uuid::new_v4();
    receipts.save(oldest, Totals::default());
    let start = Instant::now();
    let generation = Uuid::new_v4();
    assert!(matches!(receipts.next(generation, start), Some(ToCenter::LateUsage { attempt, .. }) if attempt == oldest));
    assert!(receipts.next(generation, start + RECEIPT_RETRY - POLL).is_none());
    assert!(matches!(receipts.next(generation, start + RECEIPT_RETRY), Some(ToCenter::LateUsage { attempt, .. }) if attempt == oldest));
    assert!(matches!(receipts.next(generation, start + Duration::from_secs(601)),
        Some(ToCenter::LateUsage { attempt, .. }) if attempt == oldest));
    receipts.ack(oldest);
    assert!(receipts.next(generation, start + Duration::from_secs(610)).is_none());

    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let totals = Totals { input: 3, output: 4, total: 7 };
    receipts.save(first, totals);
    receipts.save(first, Totals::default());
    receipts.save(second, Totals::default());
    let now = Instant::now();
    assert!(matches!(receipts.next(generation, now), Some(ToCenter::LateUsage { attempt, totals: sent }) if attempt == first && sent == totals));
    receipts.ack(first);
    assert!(matches!(receipts.next(Uuid::new_v4(), now), Some(ToCenter::LateUsage { attempt, .. }) if attempt == second));
}

#[test]
fn remote_usage_survives_restart_until_center_confirms() {
    let root = tempfile::tempdir().unwrap();
    let attempt = Uuid::new_v4();
    let totals = Totals { input: 2, output: 3, total: 5 };
    let receipts = Receipts::open(root.path()).unwrap();
    receipts.save(attempt, totals);
    receipts.save(attempt, Totals::default());
    drop(receipts);
    let receipts = Receipts::open(root.path()).unwrap();
    assert!(matches!(receipts.next(Uuid::new_v4(), Instant::now()),
        Some(ToCenter::LateUsage { attempt: id, totals: sent }) if id == attempt && sent == totals));
    receipts.ack(attempt);
    drop(receipts);
    let receipts = Receipts::open(root.path()).unwrap();
    assert!(receipts.next(Uuid::new_v4(), Instant::now()).is_none());
}

#[test]
fn unconfirmed_usage_does_not_evict_or_starve_older_attempts() {
    let receipts = Receipts::default();
    let generation = Uuid::new_v4();
    for n in 1..=4097 {
        receipts.save(Uuid::from_u128(n), Totals::default());
    }
    let start = Instant::now();
    for n in 1..=4097 {
        let now = start + Duration::from_millis(n * 5);
        assert!(matches!(receipts.next(generation, now),
            Some(ToCenter::LateUsage { attempt, .. }) if attempt == Uuid::from_u128(n.into())));
    }
}

#[test]
fn a_quota_rejection_puts_the_node_in_cooldown_over_the_same_connection() {
    let root = tempfile::tempdir().unwrap();
    let center = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let (ws, worker) = socket_pair(&center, &stop, "192.0.2.1", "", true);
    let id = Uuid::new_v4();
    let mut session = register_raw(ws, id);
    let catalog = expect_catalog(&mut session);
    let qualified = report(id, &catalog, 1);
    publish(&mut session, &qualified);
    let dispatch = thread::spawn({
        let center = Arc::clone(&center);
        move || {
            center.pool.dispatch(
                "alice",
                Uuid::new_v4(),
                ClientResponse::new(&json!({"model":MODEL})),
                Instant::now() + LIMIT,
                &mut |_| panic!("rejected task emitted data"),
                &|| false,
            )
        }
    });
    let ToNode::Dispatch(job) = session.expect(&|| false).unwrap() else {
        panic!("qualified node did not receive a dispatch");
    };
    session.send(ToCenter::Rejected {
        attempt: job.attempt,
        fault: Fault::Quota(Some(7)),
    }).unwrap();
    session.flush().unwrap();
    assert!(matches!(dispatch.join().unwrap(), Err(Fault::Quota(Some(1..=7)))));
    session.send(ToCenter::Report(Cow::Borrowed(&qualified))).unwrap();
    assert!(matches!(session.expect(&|| false).unwrap(), ToNode::Cooling(1..=7)));
    session.send(ToCenter::Leave).unwrap();
    session.flush().unwrap();
    worker.join().unwrap();
    assert!(!center.pool.rows().1[0].online);
}

#[test]
fn center_closes_links_that_skip_or_repeat_registration() {
    let root = tempfile::tempdir().unwrap();
    let center = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let id = Uuid::new_v4();

    let (ws, worker) = socket_pair(&center, &stop, "192.0.2.1", "", true);
    let mut session = Protocol::new(ws);
    session.send(ToCenter::Heartbeat(advert(id))).unwrap();
    assert_eq!(session.expect::<ToNode<'_>>(&|| false).err(), Some(Fault::Offline));
    worker.join().unwrap();
    assert!(center.pool.rows().1.is_empty());

    let (ws, worker) = socket_pair(&center, &stop, "192.0.2.1", "", true);
    let mut session = register_raw(ws, id);
    let _ = expect_catalog(&mut session);
    session.send(ToCenter::Register(advert(id))).unwrap();
    assert_eq!(session.expect::<ToNode<'_>>(&|| false).err(), Some(Fault::Offline));
    worker.join().unwrap();
    assert!(!center.pool.rows().1[0].online);
}

#[test]
fn node_rejects_work_before_qualification_and_at_expired_dispatch_deadlines() {
    let (client, peer) = mem_pair();
    let id = Uuid::new_v4();
    let catalog = test_catalog(MODEL);
    let node = thread::spawn({
        let catalog = catalog.clone();
        move || {
            let ws = websocket::client(client, "center.invalid:8317", "", true, &|| false).unwrap();
            node_session(
                (ws, &Link::new("registration")),
                &|_| test_model() as Arc<dyn Endpoint>,
                &|_| report(id, &catalog, 1),
                &|_| Ok(Cache::Current),
                &|| true,
                &|_, _| (),
                (&Arc::default(), &Intake::default()),
            )
        }
    });
    let mut session = raw_center(peer, true);
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Register(advert) if advert.id == id && advert.models.is_empty()
    ));
    session.send(ToNode::Registered).unwrap();
    session.flush().unwrap();
    let early = Uuid::new_v4();
    session.send(ToNode::Dispatch(test_job(early, 1000))).unwrap();
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Rejected { attempt, fault: Fault::Offline } if attempt == early
    ));
    session.send(ToNode::Catalog(Cow::Owned(catalog))).unwrap();
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Report(report) if report.advert.models == [MODEL]
    ));
    let expired = Uuid::new_v4();
    session.send(ToNode::Dispatch(test_job(expired, 0))).unwrap();
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Rejected { attempt, fault: Fault::Deadline } if attempt == expired
    ));
    session.send(ToNode::Registered).unwrap();
    session.flush().unwrap();
    assert_eq!(node.join().unwrap(), Err(Fault::Broken));
}

#[test]
fn stale_ws_catalog_after_health_sync_does_not_abort_inflight_reply() {
    use super::super::settings;

    let root = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let rt = configured_runtime(
        root.path(),
        id,
        Config { sharing: true, ..Config::default() },
    );
    let original = test_catalog(MODEL);
    let mut newest = original.clone();
    newest.serial += 1;
    newest.model = "alternate".into();
    newest.models.push(newest.model.clone());
    newest.versions.insert(newest.model.clone(), Uuid::new_v4());
    let (client, peer) = mem_pair();
    let (node, catalog) = (Arc::clone(&rt), original.clone());
    let worker = thread::spawn(move || {
        let ws = websocket::client(client, "center.invalid:8317", "", true, &|| false).unwrap();
        node_session(
            (ws, &Link::new("registration")),
            &|_| test_model() as Arc<dyn Endpoint>,
            &|_| report(id, &catalog, 1),
            &|next| node.receive_catalog(next),
            &|| true,
            &|_, _| (),
            (&node.receipts, &node.node.intake),
        )
    });
    let mut session = raw_center(peer, true);
    assert!(matches!(session.expect(&|| false).unwrap(), ToCenter::Register(_)));
    session.send(ToNode::Registered).unwrap();
    session.flush().unwrap();
    session.send(ToNode::Catalog(Cow::Borrowed(&original))).unwrap();
    assert!(matches!(session.expect(&|| false).unwrap(), ToCenter::Report(_)));
    let attempt = Uuid::new_v4();
    session.send(ToNode::Dispatch(test_job(attempt, 1_000))).unwrap();
    assert!(matches!(
        session.expect(&|| false).unwrap(),
        ToCenter::Reply { attempt: id, event: Event::Started, .. } if id == attempt
    ));
    let c = settings::open(root.path()).unwrap();
    settings::cache(&c, &newest, false).unwrap();
    session.send(ToNode::Catalog(Cow::Borrowed(&original))).unwrap();
    session.flush().unwrap();
    session.send(ToNode::Credit { attempt, count: 1 }).unwrap();
    // 补报可以与回复交错；核对同一次调用仍能返回正文及最终用量。
    let mut chunk = false;
    let mut usage = false;
    let mut finished = false;
    for _ in 0..4 {
        match session.expect(&|| false).unwrap() {
            ToCenter::Reply { attempt: id, event, .. } if id == attempt => match event {
                Event::Chunk(_) => chunk = true,
                Event::Usage(_) => usage = true,
                Event::Finished(sample, None) => {
                    finished = sample.success;
                    break;
                }
                _ => panic!("旧目录不应改变当前请求"),
            },
            ToCenter::LateUsage { attempt: id, .. } => assert_eq!(id, attempt),
            _ => panic!("旧目录不应改变当前请求"),
        }
    }
    assert!(chunk && usage && finished);
    assert_eq!(settings::stored_for(&c, false).unwrap().models, newest.models);
    drop(session);
    assert_eq!(worker.join().unwrap(), Err(Fault::Offline));
}

#[test]
fn tcp_finishing_after_node_stop_does_not_lookup_or_send_login() {
    let root = tempfile::tempdir().unwrap();
    let rt = runtime(root.path());
    let (client, mut peer) = mem_pair();
    let stop = AtomicBool::new(false);
    join_with(
        &rt,
        &stop,
        &Mutex::default(),
        ("center.invalid", 8317),
        |_, _, _, _| {
            stop.store(true, Relaxed);
            Ok(client.clone())
        },
        || panic!("已停用共享，不应再读取登录名"),
        |_| panic!("已停用共享，不应重连"),
    );
    drop(client);
    let mut request = Vec::new();
    std::io::Read::read_to_end(&mut peer, &mut request).unwrap();
    assert!(request.is_empty());
}

#[test]
fn node_status_clears_cooldown_and_leaves_cleanly_after_maintenance() {
    use jchtools_foundation::app_exit::Phase;

    let root = tempfile::tempdir().unwrap();
    let rt = runtime(root.path());
    let (client, peer) = mem_pair();
    let stop = AtomicBool::new(false);
    let status = Mutex::new(NodeStatus::Failed("维护中"));
    let _ = rt.node.intake.phase(Phase::Prepare);
    thread::scope(|scope| {
        let center = scope.spawn(|| {
            let mut session = raw_center(peer, false);
            let ToCenter::Register(registered) = session.expect(&|| false).unwrap() else {
                panic!("节点未注册");
            };
            session.send(ToNode::Registered).unwrap();
            assert!(matches!(session.expect(&|| false).unwrap(), ToCenter::Heartbeat(advert) if advert.id == registered.id));
            session.send(ToNode::Cooling(7)).unwrap();
            session.flush().unwrap();
            wait_for(|| lock(&status).text() == "冷却剩余 7 秒");
            session.send(ToNode::Heartbeat).unwrap();
            session.flush().unwrap();
            wait_for(|| lock(&status).text() == "已连接中心");
            stop.store(true, Relaxed);
            assert!(matches!(session.expect(&|| false).unwrap(), ToCenter::Leave));
        });
        join_with(
            &rt,
            &stop,
            &status,
            ("center.invalid", 8317),
            |_, _, _, _| Ok(client.clone()),
            String::new,
            |_| {
                assert_eq!(lock(&status).text(), "维护中");
                let _ = rt.node.intake.phase(Phase::Cancel);
            },
        );
        center.join().unwrap();
    });
    assert_eq!(lock(&status).text(), "未共享");
}

#[test]
fn reconnect_status_distinguishes_occupied_ip_from_a_bad_upgrade() {
    use std::cell::Cell;

    let root = tempfile::tempdir().unwrap();
    let center = runtime(root.path());
    let center_stop = Arc::new(AtomicBool::new(false));
    let (ws, owner_worker) = socket_pair(&center, &center_stop, "192.0.2.1", "", false);
    let mut owner = register_raw(ws, Uuid::new_v4());
    heartbeat_ack(&mut owner);

    let (client, server) = mem_pair();
    let worker = {
        let center = Arc::clone(&center);
        let stop = Arc::clone(&center_stop);
        thread::spawn(move || serve_socket(center, stop, server, "192.0.2.1"))
    };
    let stop = AtomicBool::new(false);
    let status = Mutex::default();
    let attempts = Cell::new(0);
    let waited = Cell::new(false);
    join_with(
        &center,
        &stop,
        &status,
        ("center.invalid", 8317),
        |_, _, _, _| {
            attempts.set(attempts.get() + 1);
            Ok(client.clone())
        },
        String::new,
        |delay| {
            assert_eq!(lock(&status).text(), IP_OCCUPIED);
            assert!(!stop.load(Relaxed), "关闭共享后不应继续等待");
            assert!(delay > Duration::ZERO && delay <= Duration::from_secs(30));
            waited.set(true);
            stop.store(true, Relaxed);
        },
    );
    assert_eq!(attempts.get(), 1, "关闭共享后不应再次拨号");
    assert!(waited.get());
    drop(client);
    worker.join().unwrap();
    assert_eq!(lock(&status).text(), "未共享");
    assert!(center.pool.rows().1[0].online);

    let (client, mut peer) = mem_pair();
    peer.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n").unwrap();
    stop.store(false, Relaxed);
    join_with(
        &center,
        &stop,
        &status,
        ("center.invalid", 8317),
        |_, _, _, _| Ok(client.clone()),
        String::new,
        |_| {
            assert!(lock(&status).text().contains("中心节点协议无效或不兼容"));
            stop.store(true, Relaxed);
        },
    );
    assert_eq!(lock(&status).text(), "未共享");
    drop(owner);
    owner_worker.join().unwrap();
}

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
) -> (WebSocket<MemStream>, JoinHandle<()>) {
    let (client, server) = MemStream::pair();
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let server_thread = thread::spawn({
        let rt = Arc::clone(rt);
        let stop = Arc::clone(stop);
        move || serve_socket(rt, stop, server, ip)
    });
    (
        websocket::client(client, "127.0.0.1:8317", login, catalogs, &|| false).unwrap(),
        server_thread,
    )
}

fn mem_pair() -> (MemStream, MemStream) {
    let (client, server) = MemStream::pair();
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    (client, server)
}

fn raw_center(mut peer: MemStream, catalogs: bool) -> Protocol<MemStream> {
    let bytes = websocket::read_headers(&mut peer, Instant::now() + LIMIT).unwrap();
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    assert!(request.parse(&bytes).unwrap().is_complete());
    let accepted: Vec<_> = request.headers.iter().copied()
        .filter(|entry| catalogs || !entry.name.eq_ignore_ascii_case("X-Node-Model-Catalog"))
        .collect();
    Protocol::new(websocket::server(peer, &accepted).unwrap())
}

fn serve_socket(rt: Arc<Runtime>, stop: Arc<AtomicBool>, mut server: MemStream, ip: &str) {
    let bytes = websocket::read_headers(&mut server, Instant::now() + LIMIT).unwrap();
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    assert!(request.parse(&bytes).unwrap().is_complete());
    assert_eq!(request.path, Some("/internal/nodes"));
    serve(rt, stop, server, request.headers, ip);
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !ready() {
        assert!(Instant::now() < deadline, "等待节点通道状态超时");
        thread::sleep(POLL);
    }
}

fn test_model() -> Arc<Model> {
    Arc::new(Model {
        attempted_chunks: AtomicUsize::new(0),
        cancelled: mpsc::sync_channel(1).0,
    })
}

#[test]
fn node_session_reregisters_after_center_disconnect() {
    let root = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let center = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicBool::new(true));
    let model = test_model();
    let (client, server) = socket_pair(&center, &stop, "10.21.4.8", "", true);
    let node = start_node(
        client,
        id,
        Arc::clone(&model),
        Arc::clone(&active),
        Arc::default(),
    );
    wait_for(|| center.pool.available(MODEL) == 1);
    assert_eq!(center.pool.rows().1[0].ip, "10.21.4.8");

    stop.store(true, Relaxed);
    server.join().unwrap();
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));

    let center = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let (client, server) = socket_pair(&center, &stop, "10.21.5.8", "", true);
    let node = start_node(client, id, model, active.clone(), Arc::default());
    wait_for(|| center.pool.available(MODEL) == 1);
    assert_eq!(center.pool.rows().1[0].ip, "10.21.5.8");
    active.store(false, Relaxed);
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));
    stop.store(true, Relaxed);
    server.join().unwrap();
}

#[test]
fn node_session_replays_unacknowledged_usage_after_reconnect() {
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
    let active = Arc::new(AtomicBool::new(true));
    let start = |rt: &Arc<Runtime>| {
        let stop = Arc::new(AtomicBool::new(false));
        let (client, server) = socket_pair(&center, &stop, "10.22.5.8", "", true);
        let node = start_node(
            client,
            id,
            test_model(),
            Arc::clone(&active),
            Arc::clone(&rt.receipts),
        );
        (stop, node, server)
    };
    let (stop, node, server) = start(&rt);
    wait_for(|| center.pool.rows().1.iter().any(|row| row.online));
    let attempt = Uuid::new_v4();
    center.ledger.begin(attempt, id, "fake_01", day()).unwrap();
    center
        .ledger
        .finish(attempt, id, Sample::default())
        .unwrap();
    stop.store(true, Relaxed);
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));
    server.join().unwrap();

    // 模拟旧连接的业务在关闭共享后才交付用量；不可能由旧连接确认。
    let totals = Totals {
        input: 9,
        output: 11,
        total: 20,
    };
    rt.receipts.save(attempt, totals);
    let (stop, node, server) = start(&rt);
    wait_for(|| lock(&rt.receipts.0).entries.is_empty());
    active.store(false, Relaxed);
    assert_eq!(node.join().unwrap(), Err(Fault::Offline));
    stop.store(true, Relaxed);
    server.join().unwrap();
    let range = &center.ledger.snapshot(day()).unwrap().ranges[2];
    assert_eq!(range.employees[0].tokens, totals);
    assert_eq!(range.nodes[0].tokens, totals);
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
    ws: WebSocket<MemStream>,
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
                Ok(Cache::Current)
            },
            &|| active.load(Relaxed),
            &|_, catalog_online| {
                if catalog_online {
                    let _ = registered.try_send(());
                }
            },
            (&receipts, &Intake::default()),
        )
    });
    ready.recv_timeout(LIMIT).unwrap();
    worker
}

fn register_raw(ws: WebSocket<MemStream>, id: Uuid) -> Protocol<MemStream> {
    let mut protocol = Protocol::new(ws);
    protocol.send(ToCenter::Register(advert(id))).unwrap();
    assert!(matches!(
        protocol.expect(&|| false).unwrap(),
        ToNode::Registered
    ));
    protocol
}

fn expect_catalog(protocol: &mut Protocol<MemStream>) -> Catalog {
    let ToNode::Catalog(catalog) = protocol.expect(&|| false).unwrap() else {
        panic!("中心未下发目录");
    };
    catalog.into_owned()
}

fn publish(protocol: &mut Protocol<MemStream>, report: &Report) {
    protocol
        .send(ToCenter::Report(Cow::Borrowed(report)))
        .unwrap();
    heartbeat_ack(protocol);
}

fn heartbeat_ack(protocol: &mut Protocol<MemStream>) {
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
    let (client, mut server) = mem_pair();
    let catalog = test_catalog(MODEL);
    let id = Uuid::new_v4();
    let node = thread::spawn(move || {
        let ws = websocket::client(client, "127.0.0.1:8317", "", true, &|| false).unwrap();
        node_session(
            (ws, &Link::new("registration")),
            &|_| Arc::new(RemoteEndpoint::default()),
            &|_| report(id, &catalog, 1),
            &|_| panic!("旧中心不能下发目录"),
            &|| true,
            &|_, _| (),
            (&Arc::default(), &Intake::default()),
        )
    });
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

    let (client, mut server) = mem_pair();
    let id = Uuid::new_v4();
    let catalog = test_catalog(MODEL);
    let endpoint = Arc::new(Rejecting(AtomicBool::new(false)));
    let node = thread::spawn(move || {
        let ws = websocket::client(client, "127.0.0.1:8317", "", true, &|| false).unwrap();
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
                Ok(Cache::Current)
            },
            &|| true,
            &|_, _| (),
            (&Arc::default(), &Intake::default()),
        )
    });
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
    wait_for(|| rt.pool.available(MODEL) == 1);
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
            ClientResponse::new(&json!({"model":MODEL,"stream":true,"mode":"slow"})),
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
fn occupied_node_session_returns_ip_occupied_without_waiting() {
    let root = tempfile::tempdir().unwrap();
    let center = runtime(root.path());
    let stop = Arc::new(AtomicBool::new(false));
    let (ws, server) = socket_pair(&center, &stop, "127.0.0.1", "first", false);
    let mut owner = register_raw(ws, Uuid::new_v4());
    heartbeat_ack(&mut owner);

    let (denied_ws, denied_server) = socket_pair(&center, &stop, "127.0.0.1", "", false);
    let denied_id = Uuid::new_v4();
    let node = thread::spawn(move || {
        let catalog = Catalog::default();
        node_session(
            (denied_ws, &Link::new("registration")),
            &|_| test_model() as Arc<dyn Endpoint>,
            &|_| report(denied_id, &catalog, 1),
            &|_| Ok(Cache::Current),
            &|| true,
            &|_, _| (),
            (&Arc::default(), &Intake::default()),
        )
    });
    // node_session 收到占用回应立即返回 IpOccupied；退避等待属于 join 层。
    assert_eq!(node.join().unwrap(), Ok(IpOccupied));
    denied_server.join().unwrap();
    drop(owner);
    server.join().unwrap();
}

#[test]
fn backoff_and_occupied_delay_stay_within_bounds() {
    for (level, min_ms, max_ms) in [
        (0, 1_000, 1_250),
        (1, 2_000, 2_500),
        (2, 4_000, 5_000),
        (3, 4_000, 5_000),
        (u32::MAX, 4_000, 5_000),
    ] {
        let delay = backoff(level);
        assert!(delay >= Duration::from_millis(min_ms), "{level}: {delay:?}");
        assert!(delay <= Duration::from_millis(max_ms), "{level}: {delay:?}");
    }
    let occupied = occupied_delay();
    assert!(occupied >= Duration::from_secs(24));
    assert!(occupied <= Duration::from_secs(30));
}

// CS-02、CS-03、CS-05、CS-07、CS-08、CS-13：内存 WS，仅替换模型执行。
#[test]
fn ws_backpressure_cancel_and_rejoin() {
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
    wait_for(|| rt.pool.available(MODEL) == 1);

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
            ClientResponse::new(&body),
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
            ClientResponse::new(&body),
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
            input_limit: None,
            start_day: None,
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
    wait_for(|| lock(&receipts.0).entries.iter().all(|entry| entry.attempt != late));
    receipts.save(late, late_usage);
    wait_for(|| lock(&receipts.0).entries.iter().all(|entry| entry.attempt != late));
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
fn dated_reply_keeps_legacy_started_frame_and_optional_wait_hint() {
    #[derive(Deserialize)]
    struct LegacyReply {
        event: Event,
    }

    let mut value = serde_json::to_value(ToCenter::reply(
        Uuid::nil(),
        Event::StartedOn(20_261_216),
    ))
    .unwrap();
    let data = value["data"].take();
    assert_eq!(data["start_day"], 20_261_216);
    let legacy: LegacyReply = serde_json::from_value(data).unwrap();
    assert!(matches!(legacy.event, Event::Started));

    let legacy = serde_json::json!({
        "kind": "reply",
        "data": {
            "attempt": Uuid::nil(),
            "event": {"Finished":[{"success":false,"cancelled":false,"first_ms":null,"generation_ms":0},"Offline"]}
        }
    });
    assert!(matches!(
        serde_json::from_value::<ToCenter<'static>>(legacy).unwrap(),
        ToCenter::Reply {
            start_day: None,
            event: Event::Finished(Sample { retry_after: None, .. }, Some(Fault::Offline)),
            ..
        }
    ));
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
