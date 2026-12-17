//! 固定中心只在本机持有目标地址时启动。网络故障不能中止凭据维护。
use super::{
    day, http, node, scheduler, settings, wire, Catalog, Config, Endpoint, Event, Fault, Job,
    Ledger, Monitor, Runtime, Uuid,
};
use crate::service_exit::{Intake, Task};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, RwLock,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) struct Service {
    quit: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
pub(crate) fn start(root: PathBuf, intake: Intake) -> Service {
    start_with(root, intake, settings::local_center_target)
}

fn start_with(
    root: PathBuf,
    intake: Intake,
    center_target: impl FnMut() -> Option<(&'static str, u16)> + Send + 'static,
) -> Service {
    let quit = Arc::new(AtomicBool::new(false));
    let stop = quit.clone();
    let worker = thread::Builder::new()
        .name("codeagent-sharing".into())
        .spawn(move || {
            if let Err(reason) = run(&root, &stop, intake, center_target) {
                tracing::error!(event="sharing_unavailable",%reason,"共享后台不可用，凭据维护继续");
            }
        })
        .map_err(|_| tracing::error!(event = "sharing_thread_failed", "无法启动共享后台"))
        .ok();
    Service { quit, worker }
}
impl Drop for Service {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Runtime {
    fn new(root: &Path, config: Config, id: Uuid, intake: Intake) -> Result<Self, String> {
        let ledger = Arc::new(Ledger::open(root)?);
        let catalog = Catalog::default().updated(&config);
        let pool = scheduler::Pool::new(ledger.clone());
        pool.set_catalog(&catalog);
        Ok(Self {
            receipts: Arc::default(),
            local_publication: Mutex::default(),
            root: root.to_owned(),
            catalog: RwLock::new(Arc::new(catalog)),
            node: Arc::new(node::Node::new(id, ledger.clone(), config.clone(), intake)),
            pool,
            config: RwLock::new(config),
            ledger,
            stopped: AtomicBool::new(false),
        })
    }

    // 本机完成通知和周期心跳共用发布顺序，避免旧负载、额度覆盖新状态。
    fn publish_local(&self, generation: Uuid) -> bool {
        let _guard = self
            .local_publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.pool.report(generation, self.node.report(generation))
    }

    fn publish_catalog(&self, catalog: Catalog) {
        let mut current = self
            .catalog
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if **current != catalog {
            self.pool.set_catalog(&catalog);
            *current = Arc::new(catalog);
        }
    }

    pub(super) fn receive_catalog(&self, catalog: Arc<Catalog>) -> Result<(), String> {
        let config = self
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !config.sharing || self.stopped.load(Ordering::Acquire) {
            return Err("共享已关闭".into());
        }
        settings::cache(&settings::open(&self.root)?, &catalog, true)?;
        self.node.catalog(catalog);
        Ok(())
    }
}
struct Role {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}
impl Role {
    fn launch(work: impl FnOnce(Arc<AtomicBool>) + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .spawn(move || work(flag))
            .map_err(|_| "网络线程启动失败")?;
        Ok(Self { stop, thread })
    }
    fn ended(&self) -> bool {
        self.thread.is_finished()
    }
    fn retire(self, pending: &mut Vec<JoinHandle<()>>) {
        self.stop.store(true, Ordering::Release);
        let end = Instant::now() + Duration::from_secs(3);
        while !self.ended() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        if self.ended() {
            let _ = self.thread.join();
        } else {
            tracing::warn!(event = "sharing_drain_timeout", "连接仍在排空，已撤销角色");
            pending.push(self.thread);
        }
    }
}
// 本机尝试结束后立刻发布新的刷新状态和额度；不能让紧随而来的请求读到旧心跳。
struct LocalEndpoint {
    endpoint: Arc<dyn Endpoint>,
    runtime: std::sync::Weak<Runtime>,
    generation: Uuid,
}
impl Endpoint for LocalEndpoint {
    fn execute(
        &self,
        job: Job,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault> {
        let report = || {
            if let Some(rt) = self.runtime.upgrade() {
                rt.publish_local(self.generation);
            }
        };
        let result = self.endpoint.execute(
            job,
            &mut |event| {
                if matches!(event, Event::Finished(..)) {
                    report();
                }
                emit(event)
            },
            cancel,
        );
        if result.is_err() {
            report();
        }
        result
    }
}
struct Center {
    role: Role,
    host: &'static str,
}
struct Roles {
    rt: Arc<Runtime>,
    center: Option<Center>,
    remote: Option<Role>,
    local: Option<(Uuid, Uuid)>,
    local_retry: Option<Instant>,
    node_status: Arc<Mutex<String>>,
    center_status: String,
    draining: Vec<JoinHandle<()>>,
}
impl Roles {
    fn start_center(&mut self, (host, port): (&'static str, u16)) {
        let operation_id = jchtools_foundation::logging::new_operation_id();
        tracing::info!(event = "sharing_listen_requested", %operation_id, %host, port, "请求启动共享中心监听");
        let listen = TcpListener::bind((host, port))
            .map_err(|error| {
                tracing::error!(event = "sharing_listen_setup_failed", %operation_id, stage = "bind", kind = ?error.kind(), os_code = error.raw_os_error(), "共享中心监听设置失败");
                error
            })
            .and_then(|socket| {
                socket.set_nonblocking(true).map_err(|error| {
                    tracing::error!(event = "sharing_listen_setup_failed", %operation_id, stage = "set_nonblocking", kind = ?error.kind(), os_code = error.raw_os_error(), "共享中心监听设置失败");
                    error
                })?;
                Ok(socket)
            })
            .map_err(|error| error.to_string())
            .and_then(|socket| {
                let rt = self.rt.clone();
                Role::launch(move |stop| http::listen(socket, &rt, &stop)).map_err(|error| {
                    tracing::error!(event = "sharing_listen_setup_failed", %operation_id, stage = "launch", reason = "thread_spawn_failed", "共享中心监听设置失败");
                    error
                })
            });
        match listen {
            Ok(role) => {
                tracing::info!(event = "sharing_listen_started", %operation_id, %host, port, "共享中心监听已启动");
                self.center = Some(Center { role, host });
                self.center_status = format!("正在监听 {host}:{port}");
            }
            Err(reason) => {
                tracing::error!(event = "sharing_listen_failed", %operation_id, %host, port, "无法启动共享中心监听");
                self.center_status = format!("无法监听 {host}:{port}：{reason}");
            }
        }
    }
    fn detach(&mut self) {
        self.local_retry = None;
        if let Some((id, generation)) = self.local.take() {
            self.rt.pool.disconnect(id, generation);
        }
        if let Some(role) = self.remote.take() {
            role.retire(&mut self.draining);
        }
    }
    fn retire_center(&mut self) {
        if let Some(center) = self.center.take() {
            center.role.retire(&mut self.draining);
        }
    }
    fn share(&mut self) {
        let sharing = self
            .rt
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sharing;
        let status = if !sharing {
            "未共享"
        } else if let Some(center) = &self.center {
            let generation = Uuid::new_v4();
            let advert = self.rt.node.report(generation).advert;
            let id = advert.id;
            // 双机集成测试共用回环监听，给中心本机单独的节点地址。
            let ip = center.host;
            #[cfg(feature = "test-hooks")]
            let ip = if ip == "127.0.0.1" { "127.0.0.2" } else { ip };
            if self.rt.pool.register(
                generation,
                advert,
                ip,
                &super::login::current(),
                Arc::new(LocalEndpoint {
                    endpoint: self.rt.node.endpoint(generation),
                    runtime: Arc::downgrade(&self.rt),
                    generation,
                }),
            ) {
                self.local = Some((id, generation));
                self.rt.node.catalog(self.rt.catalog());
                self.rt.publish_local(generation);
                "已接入本机中心"
            } else {
                self.local_retry = Some(Instant::now() + wire::occupied_delay());
                wire::IP_OCCUPIED
            }
        } else {
            let rt = self.rt.clone();
            let status = Arc::new(Mutex::new("正在连接中心".into()));
            self.node_status = status.clone();
            match Role::launch(move |stop| wire::join(rt, stop, status, settings::target())) {
                Ok(role) => {
                    self.remote = Some(role);
                    return;
                }
                Err(_) => "共享连接线程启动失败",
            }
        };
        self.node_status = Arc::new(Mutex::new(status.into()));
    }
    fn recheck(
        &mut self,
        c: &rusqlite::Connection,
        target: Option<(&'static str, u16)>,
    ) -> Result<(), String> {
        if self.center.is_some() == target.is_some() {
            return Ok(());
        }
        self.detach();
        self.rt.node.catalog(Arc::default());
        self.retire_center();
        self.center_status.clear();
        let config = settings::stored_for(c, target.is_some())?;
        self.rt.node.update(config.clone());
        if let Some(target) = target {
            self.rt
                .publish_catalog(settings::center_catalog(c, &config)?);
            self.start_center(target);
        }
        *self
            .rt
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
        self.share();
        Ok(())
    }

    fn change(
        &mut self,
        c: &rusqlite::Connection,
        config: &Config,
        section: settings::Section,
    ) -> Result<(), String> {
        let target = settings::local_center_target();
        let center = target.is_some();
        if !center {
            self.recheck(c, target)?;
        }
        let (next, catalog) = settings::apply(c, config, section, center)?;
        let rejoin = next.sharing != self.rt.config().sharing;
        self.rt.node.update(next.clone());
        if let Some(catalog) = catalog {
            self.rt.publish_catalog(catalog);
            if self.local.is_some() && next.sharing {
                self.rt.node.catalog(self.rt.catalog());
            }
        }
        *self
            .rt
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
        if rejoin {
            self.detach();
            self.share();
            tracing::info!(event = "sharing_role_updated", "本机共享状态已更新");
        } else {
            self.tick();
        }
        Ok(())
    }
    fn tick(&mut self) {
        self.draining.retain(|worker| !worker.is_finished());
        if self.local.is_some() || self.remote.is_some() {
            self.rt.node.drive();
        }
        if self.center.as_ref().is_some_and(|c| c.role.ended()) {
            self.detach();
            self.retire_center();
            tracing::error!(event = "sharing_listener_stopped", "共享中心监听意外中止");
            self.center_status = "共享中心监听意外中止".into();
            self.share();
        }
        if self.remote.as_ref().is_some_and(Role::ended) {
            self.detach();
            self.node_status = Arc::new(Mutex::new("共享连接已停止，请重新开启共享".into()));
        }
        if self.local_retry.is_some_and(|due| Instant::now() >= due) {
            self.local_retry = None;
            self.share();
        } else if let Some((_, generation)) = self.local {
            if !self.rt.publish_local(generation) {
                self.detach();
                self.share();
            }
        }
    }
    fn report(&self) -> Monitor {
        let (summary, nodes) = if self.center.is_some() {
            self.rt.pool.rows()
        } else {
            (String::new(), Vec::new())
        };
        let (today, incomplete) = self.rt.ledger.today(day()).unwrap_or((0, true));
        let cooldown = self.local.map_or(0, |(id, _)| self.rt.pool.cooldown(id));
        let node_status = if cooldown > 0 {
            format!("冷却剩余 {cooldown} 秒")
        } else {
            self.node_status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        Monitor {
            center: self.center.is_some(),
            center_status: self.center_status.clone(),
            node_status,
            model_states: self.rt.node.states(),
            catalog_changed: false,
            catalog_ws_revision: 0,
            active: self.rt.node.active(),
            refreshing: self.rt.node.refreshing(),
            today,
            incomplete,
            summary,
            nodes,
        }
    }
}
impl Drop for Roles {
    fn drop(&mut self) {
        self.rt.stopped.store(true, Ordering::Release);
        let mut config = self.rt.config();
        config.sharing = false;
        self.rt.node.update(config);
        self.detach();
        self.retire_center();
        let intake = &self.rt.node.intake;
        if intake.stopping() {
            // 角色切换时已撤销的旧连接也属于此后台，不能随进程中途结束。
            for worker in self.draining.drain(..) {
                let _ = worker.join();
            }
        }
        // 旧代调用可跨重连运行，须等实际调用和按需刷新释放。
        let until = Instant::now() + Duration::from_secs(3);
        while !self.rt.node.idle() || (intake.stopping() && !intake.idle()) {
            if !intake.stopping() && Instant::now() >= until {
                tracing::warn!(
                    event = "sharing_node_drain_timeout",
                    "本机共享调用未在维护期限内退出"
                );
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}
fn run(
    root: &Path,
    stop: &AtomicBool,
    intake: Intake,
    mut center_target: impl FnMut() -> Option<(&'static str, u16)>,
) -> Result<(), String> {
    let c = settings::open(root)?;
    let instance = settings::initialize(&c)?;
    let center = center_target();
    let rt = Arc::new(Runtime::new(
        root,
        settings::stored_for(&c, center.is_some())?,
        settings::node_id(&c)?,
        intake,
    )?);
    let mut roles = Roles {
        rt,
        center: None,
        remote: None,
        local: None,
        local_retry: None,
        node_status: Arc::default(),
        center_status: String::new(),
        draining: Vec::new(),
    };
    if stop.load(Ordering::Acquire) || roles.rt.node.intake.stopping() {
        return Ok(());
    }
    if let Some(target) = center {
        roles
            .rt
            .publish_catalog(settings::center_catalog(&c, &roles.rt.config())?);
        roles.start_center(target);
    }
    roles.share();
    let mut report = Instant::now();
    let mut address_check = Instant::now() + Duration::from_secs(5);
    let mut receipt = None;
    let mut probe: Option<(i64, JoinHandle<Result<(), Fault>>)> = None;
    while !stop.load(Ordering::Acquire) && !roles.rt.node.intake.stopping() {
        if Instant::now() >= address_check {
            address_check = Instant::now() + Duration::from_secs(5);
            let target = center_target();
            if (target.is_none() || roles.center_status.is_empty())
                && roles.center.is_some() != target.is_some()
            {
                if let Err(reason) = roles.recheck(&c, target) {
                    tracing::warn!(event="sharing_address_check_failed", %reason, "中心角色更新失败");
                }
                report = Instant::now();
            }
        }
        roles.tick();
        // 操作只执行一次。状态写入或回执暂时失败不能关闭已在工作的角色。
        if receipt.is_none() && probe.as_ref().is_some_and(|(_, work)| work.is_finished()) {
            if let Some((id, work)) = probe.take() {
                let result = work.join().unwrap_or(Err(Fault::Broken));
                receipt = Some((id, result.err().map_or("", Fault::message).to_owned()));
                report = Instant::now();
            }
        }
        if receipt.is_none() && !roles.rt.node.intake.paused() {
            if let Ok(Some((id, action))) = settings::pending(&c, &instance) {
                let task = if matches!(&action, settings::Control::Probe(..)) {
                    Task::Node
                } else {
                    Task::Settings
                };
                let Some(work) = roles.rt.node.intake.start(task) else {
                    continue;
                };
                let result = match action {
                    settings::Control::Save(config) => {
                        roles.change(&c, &config, settings::Section::All)
                    }
                    settings::Control::Update(config, section) => {
                        roles.change(&c, &config, section)
                    }
                    settings::Control::Probe(model, request_id) => {
                        if probe.is_some() {
                            Err("本机测试正在进行".into())
                        } else if !settings::stored(&c)
                            .is_ok_and(|cfg| cfg.sharing && cfg.models.contains(&model))
                        {
                            Err("共享状态或模型目录已变化，请重新测试".into())
                        } else if settings::claim_probe(&c, id).is_err() {
                            Err("无法登记本机测试".into())
                        } else {
                            let node = roles.rt.node.clone();
                            match thread::Builder::new()
                                .name("sharing-manual".into())
                                .spawn(move || {
                                    let _work = work;
                                    let _span = tracing::info_span!("sharing_manual", %request_id).entered();
                                    tracing::info!(event = "sharing_manual_started", %request_id, "后台开始本机测试");
                                    let result = node.manual(&model);
                                    tracing::info!(event = "sharing_manual_finished", %request_id, ?result, "后台本机测试结束");
                                    result
                                })
                            {
                                Ok(work) => {
                                    probe = Some((id, work));
                                    continue;
                                }
                                Err(_) => Err("无法启动本机测试".into()),
                            }
                        }
                    }
                    settings::Control::RecheckAddress => roles.recheck(&c, center_target()),
                };
                if let Err(reason) = &result {
                    tracing::warn!(event="sharing_change_failed",%reason,"共享操作未生效");
                }
                receipt = Some((id, result.err().unwrap_or_default()));
                report = Instant::now();
            }
        }
        if Instant::now() >= report {
            let mut snapshot = roles.report();
            snapshot.catalog_changed = settings::changed(&c);
            snapshot.catalog_ws_revision = settings::ws_revision(&c);
            if settings::publish(&c, &snapshot).is_err() {
                tracing::warn!(event = "sharing_status_failed", "无法发布共享状态");
            }
            report = Instant::now() + Duration::from_secs(1);
        }
        if let Some((id, message)) = &receipt {
            if settings::respond(&c, *id, message).is_ok() {
                receipt = None;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    let exiting = roles.rt.node.intake.stopping();
    drop(roles);
    if let Some((id, work)) = probe {
        let result = work.join().unwrap_or(Err(Fault::Broken));
        if exiting {
            let _ = settings::respond(&c, id, result.err().map_or("", Fault::message));
        }
    }
    if exiting {
        if let Some((id, message)) = receipt {
            let _ = settings::respond(&c, id, &message);
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn cs10_center_is_not_ready_until_background_address_check_completes() {
    use std::net::TcpStream;
    use std::sync::mpsc;

    let root = tempfile::tempdir().unwrap();
    let store = settings::open(root.path()).unwrap();
    let reserved = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let target = ("127.0.0.1", reserved.local_addr().unwrap().port());
    let (started, checking) = mpsc::channel();
    let (finish, result) = mpsc::channel();
    let service = start_with(root.path().to_owned(), Intake::default(), move || {
        started.send(()).unwrap();
        result
            .recv_timeout(Duration::from_secs(2))
            .ok()
            .and_then(settings::local_target)
    });
    checking.recv_timeout(Duration::from_secs(2)).unwrap();
    let monitor = || {
        store.query_row("SELECT v FROM settings WHERE k='monitor'", [], |row| {
            row.get::<_, String>(0)
        })
    };
    assert!(matches!(
        monitor(),
        Err(rusqlite::Error::QueryReturnedNoRows)
    ));
    drop(reserved);
    finish.send(target).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let (_, report): (i64, Monitor) = loop {
        if let Ok(json) = monitor() {
            break serde_json::from_str(&json).unwrap();
        }
        assert!(Instant::now() < deadline, "等待隔离中心启动超时");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(report.center, "{}", report.center_status);
    assert_eq!(report.node_status, "未共享");
    drop(TcpStream::connect(target).unwrap());
    drop(service);
    assert!(TcpStream::connect(target).is_err());
}

#[cfg(test)]
#[test]
fn app_exit_pauses_center_intake_and_closes_incomplete_requests_only_on_stop() {
    use jchtools_foundation::app_exit::Phase;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpStream};

    let root = tempfile::tempdir().unwrap();
    Ledger::open(root.path()).unwrap();
    rusqlite::Connection::open(root.path().join("sharing-usage.sqlite3"))
        .unwrap()
        .execute("INSERT INTO allowed_accounts VALUES ('allowed')", [])
        .unwrap();
    let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = ("127.0.0.1", reserved.local_addr().unwrap().port());
    drop(reserved);
    let address = SocketAddr::from(([127, 0, 0, 1], target.1));
    let intake = Intake::default();
    let service = start_with(root.path().to_owned(), intake.clone(), move || Some(target));
    let until = Instant::now() + Duration::from_secs(2);
    let first = loop {
        if let Ok(stream) = TcpStream::connect_timeout(&address, Duration::from_millis(50)) {
            break stream;
        }
        assert!(Instant::now() < until, "等待共享中心启动超时");
        thread::sleep(Duration::from_millis(10));
    };
    let request = |mut socket: TcpStream| {
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket.write_all(b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer allowed\r\nContent-Length: 1\r\nExpect: 100-continue\r\n\r\n").unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        (reader, line)
    };

    let (mut first, line) = request(first);
    assert_eq!(line, "HTTP/1.1 100 Continue\r\n");
    assert_eq!(intake.phase(Phase::Prepare), ["模型共享中心请求"]);
    let (rejected, line) = request(TcpStream::connect(address).unwrap());
    assert!(line.starts_with("HTTP/1.1 503 "), "{line}");
    drop(rejected);

    let _ = intake.phase(Phase::Cancel);
    let (_second, line) = request(TcpStream::connect(address).unwrap());
    assert_eq!(line, "HTTP/1.1 100 Continue\r\n");
    first.get_mut().write_all(b"x").unwrap();
    let mut line = String::new();
    first.read_line(&mut line).unwrap();
    assert_eq!(line, "\r\n");
    line.clear();
    first.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 400 "), "{line}");

    assert_eq!(intake.phase(Phase::Prepare), ["模型共享中心请求"]);
    let _ = intake.phase(Phase::Stop);
    drop(service);
    assert!(intake.idle());
    assert!(TcpStream::connect(address).is_err());
}

// CS-10、CS-14：在同一后台复查地址时失去中心角色，不依赖下一次保存设置。
#[cfg(test)]
#[test]
fn recheck_relinquishes_center_when_address_is_lost() {
    let root = tempfile::tempdir().unwrap();
    let store = settings::open(root.path()).unwrap();
    let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = ("127.0.0.1", reserved.local_addr().unwrap().port());
    drop(reserved);
    let mut address = Some(target);
    let _service = start_with(root.path().to_owned(), Intake::default(), move || {
        address.take()
    });
    let until = Instant::now() + Duration::from_secs(3);
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], target.1));
    while std::net::TcpStream::connect_timeout(&address, Duration::from_millis(50)).is_err() {
        assert!(Instant::now() < until);
    }
    let instance: String = store
        .query_row("SELECT v FROM settings WHERE k='instance'", [], |row| {
            row.get(0)
        })
        .unwrap();
    store
        .execute(
            "INSERT INTO controls(instance,action,expires) VALUES(?1,?2,unixepoch()+10)",
            rusqlite::params![
                instance,
                serde_json::to_string(&settings::Control::RecheckAddress).unwrap()
            ],
        )
        .unwrap();
    let id = store.last_insert_rowid();
    while store
        .query_row(
            "SELECT result IS NULL FROM controls WHERE id=?1",
            [id],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(std::net::TcpStream::connect(target).is_err());
}

// CS-02：本机中心与远端遵循相同的占用规则，退避期间不抢占已释放的地址。
#[cfg(test)]
#[test]
fn local_share_waits_for_retry_after_ip_conflict() {
    let root = tempfile::tempdir().unwrap();
    let config = Config {
        sharing: true,
        ..Config::default()
    };
    let rt =
        Arc::new(Runtime::new(root.path(), config, Uuid::new_v4(), Intake::default()).unwrap());
    let host = "192.0.2.1";
    let mut roles = Roles {
        rt: rt.clone(),
        center: Some(Center {
            role: Role::launch(|stop| {
                while !stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                }
            })
            .unwrap(),
            host,
        }),
        remote: None,
        local: None,
        local_retry: None,
        node_status: Arc::default(),
        center_status: String::new(),
        draining: Vec::new(),
    };
    let generation = Uuid::new_v4();
    let mut owner = rt.node.report(generation).advert;
    owner.id = Uuid::new_v4();
    let id = owner.id;
    assert!(rt.pool.register(
        generation,
        owner,
        host,
        "first",
        rt.node.endpoint(generation)
    ));
    let before = Instant::now();
    roles.share();
    let due = roles.local_retry.unwrap();
    assert!(due >= before + Duration::from_secs(24));
    assert!(due <= Instant::now() + Duration::from_secs(30));
    assert_eq!(roles.report().node_status, wire::IP_OCCUPIED);
    rt.pool.disconnect(id, generation);
    roles.tick();
    assert!(!roles.report().nodes[0].online);
    roles.local_retry = Some(Instant::now());
    roles.tick();
    assert_eq!(roles.report().node_status, "已接入本机中心");
    assert!(roles.report().nodes[0].online);
}

#[cfg(test)]
#[test]
fn cs01_unexpected_center_worker_exit_is_reported() {
    let root = tempfile::tempdir().unwrap();
    let rt = Arc::new(
        Runtime::new(
            root.path(),
            Config::default(),
            Uuid::new_v4(),
            Intake::default(),
        )
        .unwrap(),
    );
    let role = Role::launch(|_| {}).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while !role.ended() && Instant::now() < until {
        thread::yield_now();
    }
    let mut roles = Roles {
        rt,
        center: Some(Center {
            role,
            host: "127.0.0.1",
        }),
        remote: None,
        local: None,
        local_retry: None,
        node_status: Arc::default(),
        center_status: String::new(),
        draining: Vec::new(),
    };
    roles.tick();
    roles.tick();
    let report = roles.report();
    assert!(!report.center);
    assert!(report.center_status.contains("监听意外中止"));
    assert_eq!(report.node_status, "未共享");
}
