use super::*;
use jchtools_foundation::app_exit::Phase;
use std::sync::mpsc;

const TARGET: (&str, u16) = ("192.0.2.1", 8317);

#[derive(Default)]
pub(super) struct MemoryNetwork {
    bind_error: Option<io::ErrorKind>,
    setup_error: Option<io::ErrorKind>,
    bind_attempts: Mutex<Vec<(String, u16)>>,
    remote: Option<Mutex<Option<mpsc::Receiver<()>>>>,
}

impl Network for MemoryNetwork {
    type Listener = ();

    fn bind(&self, (ip, port): (&str, u16)) -> io::Result<()> {
        self.bind_attempts.lock().unwrap().push((ip.to_owned(), port));
        self.bind_error.map_or(Ok(()), |kind| Err(kind.into()))
    }

    fn nonblocking(&self, _: &()) -> io::Result<()> {
        self.setup_error.map_or(Ok(()), |kind| Err(kind.into()))
    }

    fn listen(_: (), _: &Arc<Runtime>, stop: &Arc<AtomicBool>) {
        while !stop.load(Ordering::Acquire) {
            thread::park_timeout(Duration::from_millis(5));
        }
    }

    fn join(&self, _: Arc<Runtime>, status: Arc<Mutex<NodeStatus>>) -> Result<Role, String> {
        let done = self.remote.as_ref()
            .and_then(|remote| remote.lock().unwrap().take())
            .ok_or("remote unavailable")?;
        Role::launch(move |stop| {
            *status.lock().unwrap() = NodeStatus::Connected { cooldown: 0, catalog_online: false };
            while !stop.load(Ordering::Acquire) {
                if done.recv_timeout(Duration::from_millis(5)) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        })
    }
}

fn make_roles(root: &Path, config: Config, network: MemoryNetwork) -> Roles<MemoryNetwork> {
    Roles {
        rt: Arc::new(Runtime::new(root, config, Uuid::new_v4(), Intake::default()).unwrap()),
        network,
        center: None,
        remote: None,
        local: None,
        local_retry: None,
        node_status: Arc::default(),
        center_status: String::new(),
        role_pending: false,
        draining: Vec::new(),
    }
}

fn until<T>(mut read: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(Instant::now() < deadline, "等待后台操作结果超时");
        thread::park_timeout(Duration::from_millis(5));
    }
}

#[test]
fn offline_receipts_recover_during_maintenance_or_final_drain_without_reconnecting() {
    for during_drain in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let roles = make_roles(root.path(), Config::default(), MemoryNetwork::default());
        let rt = roles.rt.clone();
        let db = rusqlite::Connection::open(root.path().join("sharing-pending.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_receipt BEFORE INSERT ON pending
             BEGIN SELECT RAISE(ABORT, '暂停保存远端回执'); END;",
        ).unwrap();
        let attempt = Uuid::new_v4();
        let totals = crate::sharing::Totals { input: 3, output: 4, total: 7 };
        let reopen = || crate::sharing::ledger::pending::Pending::open(root.path(), true).unwrap();
        let receive = || {
            rt.receipts.save(attempt, totals);
            assert!(reopen().entries.is_empty());
            db.execute_batch("DROP TRIGGER reject_receipt").unwrap();
        };
        if during_drain {
            let work = rt.node.intake.start(Task::Node).unwrap();
            rt.node.intake.phase(Phase::Stop);
            let shutdown = thread::spawn(move || drop(roles));
            until(|| rt.stopped.load(Ordering::Acquire).then_some(()));
            receive();
            drop(work);
            shutdown.join().unwrap();
        } else {
            receive();
            roles.report();
            assert_eq!(reopen().entries.front().map(|entry| entry.attempt), Some(attempt));
            drop(roles);
        }
        drop(db);
        drop(rt);
        let recovered = reopen();
        assert_eq!(recovered.entries.len(), 1);
        assert_eq!(recovered.entries[0].attempt, attempt);
        assert_eq!(recovered.entries[0].totals, totals);
    }
}

#[test]
fn periodic_maintenance_repairs_local_usage_without_another_call() {
    let root = tempfile::tempdir().unwrap();
    let roles = make_roles(root.path(), Config::default(), MemoryNetwork::default());
    let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_charge BEFORE INSERT ON local_day
         BEGIN SELECT RAISE(ABORT, '拒绝结算'); END;",
    ).unwrap();
    let charge = crate::sharing::Totals { input: 2, output: 3, total: 5 };
    let date = 20_260_101;
    assert!(roles.rt.ledger.local(Uuid::new_v4(), date, Some(charge)).is_err());
    db.execute_batch("DROP TRIGGER reject_charge").unwrap();
    roles.report();
    assert_eq!(roles.rt.ledger.today(date).unwrap(), (5, false));
}

#[test]
fn center_requires_a_working_listener_and_advertises_local_node_after_recovery() {
    let root = tempfile::tempdir().unwrap();
    let c = settings::open(root.path()).unwrap();
    let config = Config { sharing: true, ..Config::default() };
    settings::apply(&c, &config, settings::Section::All, true).unwrap();
    let mut roles = make_roles(root.path(), config, MemoryNetwork {
        bind_error: Some(io::ErrorKind::AddrInUse),
        ..MemoryNetwork::default()
    });
    let assert_binds = |roles: &Roles<MemoryNetwork>, count| {
        assert_eq!(*roles.network.bind_attempts.lock().unwrap(), vec![(TARGET.0.to_owned(), TARGET.1); count]);
    };
    assert!(roles.poll_address(&c, Some(TARGET)));
    let report = roles.report();
    assert!(!report.center);
    assert_eq!(report.node_status, "共享连接线程启动失败");
    assert!(report.center_status.contains("无法监听 192.0.2.1:8317"));
    assert!(report.nodes.is_empty());
    assert_binds(&roles, 1);
    assert!(!roles.poll_address(&c, Some(TARGET)));
    assert_binds(&roles, 1);

    roles.network.bind_error = None;
    roles.network.setup_error = Some(io::ErrorKind::PermissionDenied);
    roles.recheck(&c, Some(TARGET)).unwrap();
    assert!(!roles.report().center);
    let error = io::Error::from(io::ErrorKind::PermissionDenied).to_string();
    assert!(roles.report().center_status.contains(&error));
    assert_binds(&roles, 2);

    roles.network.setup_error = None;
    assert!(!roles.poll_address(&c, Some(TARGET)));
    assert!(!roles.report().center);
    assert_binds(&roles, 2);
    roles.recheck(&c, Some(TARGET)).unwrap();
    assert_binds(&roles, 3);
    let report = roles.report();
    assert!(report.center);
    assert_eq!(report.center_status, "正在监听 192.0.2.1:8317");
    assert_eq!(report.node_status, "已接入本机中心");
    assert_eq!(report.nodes.len(), 1);
    assert_eq!(report.nodes[0].ip, TARGET.0);
    assert!(report.nodes[0].online);
    assert!(!roles.poll_address(&c, Some(TARGET)));
    assert_binds(&roles, 3);

    let mut next = roles.rt.config();
    next.model = "Alternate".into();
    next.models.push(next.model.clone());
    next.capacity = 6;
    roles.change(&c, &next, settings::Section::All, Some(TARGET)).unwrap();
    assert_eq!(roles.rt.catalog().model, "Alternate");
    assert_eq!(roles.report().nodes[0].capacity, 6);
    let (id, generation) = roles.local.unwrap();
    roles.rt.pool.disconnect(id, generation);
    roles.tick();
    assert!(roles.report().nodes[0].online);
    assert_ne!(roles.local.unwrap().1, generation);
    let binds_before_loss = roles.network.bind_attempts.lock().unwrap().len();
    assert!(roles.poll_address(&c, None));
    let report = roles.report();
    assert!(!report.center);
    assert!(report.center_status.is_empty());
    assert!(report.nodes.is_empty());
    assert!(!roles.poll_address(&c, None));
    assert_binds(&roles, binds_before_loss);

    assert!(roles.poll_address(&c, Some(TARGET)));
    let report = roles.report();
    assert!(report.center);
    assert_eq!(report.center_status, "正在监听 192.0.2.1:8317");
    assert_eq!(report.nodes.len(), 1);
    assert_eq!(report.nodes[0].ip, TARGET.0);
    assert!(report.nodes[0].online);
    assert!(!roles.poll_address(&c, Some(TARGET)));
    assert_binds(&roles, binds_before_loss + 1);
}

#[test]
fn address_loss_retries_settings_and_restores_remote_sharing() {
    let root = tempfile::tempdir().unwrap();
    let c = settings::open(root.path()).unwrap();
    let config = Config {
        sharing: true,
        ..Config::default()
    };
    settings::apply(&c, &config, settings::Section::All, true).unwrap();
    let (_keep, done) = mpsc::channel();
    let mut roles = make_roles(
        root.path(),
        config,
        MemoryNetwork {
            remote: Some(Mutex::new(Some(done))),
            ..MemoryNetwork::default()
        },
    );
    assert!(roles.poll_address(&c, Some(TARGET)));
    assert!(roles.report().center);

    let unavailable = rusqlite::Connection::open_in_memory().unwrap();
    assert!(roles.recheck(&unavailable, None).is_err());
    assert!(!roles.report().center);
    assert!(roles.local.is_none());
    assert!(roles.poll_address(&unavailable, None));
    assert!(roles.poll_address(&c, None));
    until(|| matches!(roles.node_status(), NodeStatus::Connected { .. }).then_some(()));
    assert!(roles.rt.config().models.is_empty());
    assert!(!roles.poll_address(&c, None));
}

#[test]
fn losing_address_clears_bind_failure_until_address_returns() {
    let root = tempfile::tempdir().unwrap();
    let c = settings::open(root.path()).unwrap();
    let mut roles = make_roles(
        root.path(),
        Config::default(),
        MemoryNetwork {
            bind_error: Some(io::ErrorKind::AddrInUse),
            ..MemoryNetwork::default()
        },
    );
    assert!(roles.poll_address(&c, Some(TARGET)));
    assert!(roles.report().center_status.contains("无法监听"));
    roles.network.bind_error = None;
    assert!(!roles.poll_address(&c, Some(TARGET)));
    assert!(roles.poll_address(&c, None));
    assert!(roles.report().center_status.is_empty());
    assert!(!roles.poll_address(&c, None));
    assert!(roles.poll_address(&c, Some(TARGET)));
    assert!(roles.report().center);
    assert_eq!(roles.network.bind_attempts.lock().unwrap().len(), 2);
}

#[test]
fn background_overview_preserves_connected_cooldown_and_reconnect_reasons() {
    let cooling = NodeStatus::Connected { cooldown: 7, catalog_online: true };
    let cooling_text = cooling.text();
    assert_eq!(cooling.runtime(&cooling_text), (Status::Ready, Some("冷却剩余 7 秒")));
    assert!(cooling.catalog_online());
    let connecting = NodeStatus::Connecting;
    assert_eq!(connecting.runtime(&connecting.text()), (Status::Starting, Some("正在连接中心…")));
    let occupied = NodeStatus::Occupied;
    assert_eq!(occupied.runtime(&occupied.text()), (Status::Failed, Some(wire::IP_OCCUPIED)));
    let reconnect = NodeStatus::Retrying("连接中心断开：中心节点协议无效或不兼容；正在等待重连".into());
    let reconnect_text = reconnect.text();
    assert_eq!(
        reconnect.runtime(&reconnect_text),
        (Status::Failed, Some(reconnect_text.as_ref()))
    );
    assert!(!reconnect.catalog_online());
    assert_eq!(NodeStatus::Connected { cooldown: 0, catalog_online: false }.runtime("已连接中心"),
        (Status::Ready, None));
}

#[test]
fn remote_failure_is_reported_and_enabling_sharing_again_reconnects() {
    let root = tempfile::tempdir().unwrap();
    let c = settings::open(root.path()).unwrap();
    let (finish, ended) = mpsc::channel();
    let network = MemoryNetwork { remote: Some(Mutex::new(Some(ended))), ..MemoryNetwork::default() };
    let mut roles = make_roles(root.path(), Config::default(), network);
    let mut config = Config { sharing: true, ..Config::default() };
    roles.change(&c, &config, settings::Section::Preferences, None).unwrap();
    until(|| (roles.report().node_status == "已连接中心").then_some(()));
    finish.send(()).unwrap();
    until(|| {
        roles.tick();
        (roles.report().node_status == "共享连接已停止，请重新开启共享").then_some(())
    });
    config.sharing = false;
    roles.change(&c, &config, settings::Section::Preferences, None).unwrap();
    assert_eq!(roles.report().node_status, "未共享");
    let (_finish, ended) = mpsc::channel();
    roles.network.remote = Some(Mutex::new(Some(ended)));
    config.sharing = true;
    roles.change(&c, &config, settings::Section::Preferences, None).unwrap();
    until(|| (roles.report().node_status == "已连接中心").then_some(()));
}

#[test]
fn run_reports_settings_and_rejects_stale_probe_requests_before_using_credentials() {
    let root = tempfile::tempdir().unwrap();
    let store = settings::open(root.path()).unwrap();
    let intake = Intake::default();
    intake.phase(Phase::Prepare);
    let service = start_with(root.path().to_owned(), intake.clone(), || Some(TARGET), MemoryNetwork::default());
    let instance: String = until(|| store.query_row("SELECT v FROM settings WHERE k='instance'", [], |r| r.get(0)).ok());
    let send = |action: settings::Control| {
        store.execute(
            "INSERT INTO controls(instance,action,expires) VALUES(?1,?2,unixepoch()+10)",
            rusqlite::params![instance, serde_json::to_string(&action).unwrap()],
        ).unwrap();
        store.last_insert_rowid()
    };
    let receipt = |id: i64| -> Option<String> {
        store.query_row("SELECT result FROM controls WHERE id=?1", [id], |r| r.get(0)).unwrap()
    };
    let monitor = || until(|| {
        let (overview, nodes): (String, Option<String>) = store.query_row(
            "SELECT v, (SELECT v FROM settings WHERE k='monitor_nodes') FROM settings WHERE k='monitor'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).ok()?;
        let (_, mut snapshot) = serde_json::from_str::<(i64, Monitor)>(&overview).ok()?;
        if snapshot.center {
            snapshot.nodes = serde_json::from_str(&nodes?).ok()?;
        }
        Some(snapshot)
    });
    let changed = Config { sharing: true, capacity: 7, ..Config::default() };
    let saved = send(settings::Control::Save(changed.clone()));
    assert_eq!(monitor().node_status, "未共享");
    assert_eq!(receipt(saved), None);
    intake.phase(Phase::Cancel);
    assert_eq!(until(|| receipt(saved)), "");
    let view = monitor();
    assert!(view.center);
    assert!(matches!(view.nodes.as_slice(), [node] if node.online && node.ip == TARGET.0 && node.capacity == 7));

    let stale = send(settings::Control::Probe("unknown".into(), Uuid::new_v4()));
    assert_eq!(until(|| receipt(stale)), "共享状态或模型目录已变化，请重新测试");
    let probe = send(settings::Control::Probe(changed.model.clone(), Uuid::new_v4()));
    assert_eq!(until(|| receipt(probe)), Fault::NoCredential.message());

    let invalid = Config { capacity: 0, ..changed };
    let update = send(settings::Control::Update(invalid, settings::Section::Preferences));
    assert_eq!(until(|| receipt(update)), "并发上限应为 1～64");
    assert_eq!(settings::stored_for(&store, true).unwrap().capacity, 7);
    intake.phase(Phase::Stop);
    drop(service);
    assert!(intake.idle());
}

#[test]
fn exit_recovers_usage_received_during_drain_even_if_only_retry_storage_returns() {
    for database_recovers in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let roles = make_roles(root.path(), Config::default(), MemoryNetwork::default());
        let rt = roles.rt.clone();
        let db = rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_total BEFORE INSERT ON local_day
             BEGIN SELECT RAISE(ABORT, '暂停结算'); END;",
        ).unwrap();
        let journal = root.path().join("sharing-local-retry.json");
        std::fs::create_dir(&journal).unwrap();
        let work = rt.node.intake.start(Task::Node).unwrap();
        rt.node.intake.phase(Phase::Stop);
        let shutdown = thread::spawn(move || drop(roles));
        until(|| rt.stopped.load(Ordering::Acquire).then_some(()));

        let usage = crate::sharing::Totals { input: 3, output: 4, total: 7 };
        let date = 20_260_101;
        assert!(rt.ledger.local(Uuid::new_v4(), date, Some(usage)).is_err());
        std::fs::remove_dir(&journal).unwrap();
        if database_recovers {
            db.execute_batch("DROP TRIGGER reject_total").unwrap();
        }
        drop(work);
        shutdown.join().unwrap();
        drop(rt);

        let reopened = Ledger::open(root.path()).unwrap();
        if !database_recovers {
            assert!(reopened.local_write_failed(date));
            db.execute_batch("DROP TRIGGER reject_total").unwrap();
            reopened.retry_local(date);
        }
        assert_eq!(reopened.today(date).unwrap(), (7, false));
    }
}

#[test]
fn exit_drains_previously_retired_roles_and_waits_for_accepted_work() {
    let root = tempfile::tempdir().unwrap();
    let mut roles = make_roles(root.path(), Config::default(), MemoryNetwork::default());
    let intake = roles.rt.node.intake.clone();
    let pending = intake.start(Task::Settings).unwrap();
    let (release, wait) = mpsc::channel();
    let drained = Arc::new(AtomicBool::new(false));
    let finished = drained.clone();
    let role = Role::launch(move |_| {
        let _ = wait.recv();
        finished.store(true, Ordering::Release);
    })
    .unwrap();
    role.retire_with_timeout(&mut roles.draining, Duration::ZERO);
    intake.phase(Phase::Stop);
    let (done, stopped) = mpsc::channel();
    let rt = roles.rt.clone();
    let exiting = intake.clone();
    let worker = thread::spawn(move || {
        drop(roles);
        done.send((drained.load(Ordering::Acquire), exiting.idle())).unwrap();
    });
    until(|| rt.stopped.load(Ordering::Acquire).then_some(()));
    let before_retired_role = stopped.recv_timeout(Duration::from_millis(40));
    release.send(()).unwrap();
    let before_accepted_work = stopped.recv_timeout(Duration::from_millis(40));
    drop(pending);
    worker.join().unwrap();
    assert_eq!(before_retired_role, Err(mpsc::RecvTimeoutError::Timeout));
    assert_eq!(before_accepted_work, Err(mpsc::RecvTimeoutError::Timeout));
    assert_eq!(stopped.try_recv(), Ok((true, true)));
    assert_eq!(rt.receive_catalog(rt.catalog()).unwrap_err(), "共享已关闭");
}

struct CompletingEndpoint {
    runtime: Arc<Runtime>,
    capacity: u32,
    fault: Option<Fault>,
}

impl Endpoint for CompletingEndpoint {
    fn execute(&self, _: Job, emit: &mut dyn FnMut(Event) -> bool, _: &dyn Fn() -> bool) -> Result<(), Fault> {
        let mut config = self.runtime.config();
        config.capacity = self.capacity;
        self.runtime.node.update(config);
        match self.fault {
            None => {
                emit(Event::Finished(super::super::Sample::default(), None));
                Ok(())
            }
            Some(fault) => Err(fault),
        }
    }
}

#[test]
fn local_endpoint_reports_new_capacity_before_forwarding_result_or_error() {
    let root = tempfile::tempdir().unwrap();
    let rt = make_roles(root.path(), Config::default(), MemoryNetwork::default()).rt.clone();
    let generation = Uuid::new_v4();
    let advert = rt.node.report(generation).advert;
    assert!(rt.pool.register(generation, advert, TARGET.0, "", rt.node.endpoint(generation)));
    assert_eq!(rt.pool.rows().1[0].capacity, 3);
    let job = Job { request: Uuid::new_v4(), proof: 0, attempt: Uuid::new_v4(), day: 20260101, body: serde_json::json!({}), retry: false, remaining_ms: 1000 };
    let endpoint = |capacity, fault| LocalEndpoint {
        endpoint: Arc::new(CompletingEndpoint { runtime: rt.clone(), capacity, fault }),
        runtime: Arc::downgrade(&rt),
        generation,
    };
    let mut delivered = None;
    endpoint(5, None)
        .execute(job.clone(), &mut |event| {
            assert!(matches!(event, Event::Finished(..)));
            delivered = Some(rt.pool.rows().1[0].capacity);
            true
        }, &|| false)
        .unwrap();
    assert_eq!(delivered, Some(5));
    assert_eq!(endpoint(7, Some(Fault::Broken)).execute(job, &mut |_| panic!("失败无完成事件"), &|| false), Err(Fault::Broken));
    assert_eq!(rt.pool.rows().1[0].capacity, 7);
}

#[test]
fn sharing_startup_failure_retries_until_stopped_and_publishes_failure() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("not-a-directory");
    std::fs::write(&file, b"x").unwrap();
    let intake = Intake::default();
    let service = start_with(file, intake.clone(), || None, MemoryNetwork::default());
    std::thread::sleep(Duration::from_millis(120));
    intake.phase(Phase::Stop);
    drop(service);
    assert!(intake.idle());
}
