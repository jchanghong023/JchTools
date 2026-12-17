//! 固定中心只在本机持有目标地址时启动。网络故障不能中止凭据维护。
use super::{
    day, http, node, scheduler, settings, wire, Config, Endpoint, Event, Fault, Job, Ledger,
    Monitor, Runtime, Uuid,
};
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
pub(crate) fn start(root: PathBuf) -> Service {
    start_with(root, settings::local_center_target)
}

fn start_with(
    root: PathBuf,
    center_target: impl FnOnce() -> Option<(&'static str, u16)> + Send + 'static,
) -> Service {
    let quit = Arc::new(AtomicBool::new(false));
    let stop = quit.clone();
    let worker = thread::Builder::new()
        .name("codeagent-sharing".into())
        .spawn(move || {
            if let Err(reason) = run(&root, &stop, center_target) {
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
    fn new(root: &Path, config: Config, id: Uuid) -> Result<Self, String> {
        let ledger = Arc::new(Ledger::open(root)?);
        Ok(Self {
            node: Arc::new(node::Node::new(id, ledger.clone(), config.clone())),
            pool: scheduler::Pool::new(ledger.clone()),
            config: RwLock::new(config),
            ledger,
            stopped: AtomicBool::new(false),
        })
    }
}
struct Role {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Role {
    fn launch(work: impl FnOnce(Arc<AtomicBool>) + Send + 'static) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .spawn(move || work(flag))
            .map_err(|_| "网络线程启动失败")?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
    fn ended(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
}
impl Drop for Role {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.thread.take() {
            let end = Instant::now() + Duration::from_secs(3);
            while !worker.is_finished() && Instant::now() < end {
                thread::sleep(Duration::from_millis(20));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                tracing::warn!(event = "sharing_drain_timeout", "连接排空超时，已撤销角色");
            }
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
        let result = self.endpoint.execute(job, emit, cancel);
        if let Some(rt) = self.runtime.upgrade() {
            rt.pool
                .heartbeat(self.generation, rt.node.advert(self.generation));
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
        self.remote = None;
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
            let advert = self.rt.node.advert(generation);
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
    fn change(&mut self, c: &rusqlite::Connection, mut next: Config) -> Result<(), String> {
        next.validate()?;
        settings::persist(c, &next)?;
        let rejoin = next.sharing
            != self
                .rt
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sharing;
        if rejoin {
            self.detach();
        }
        *self
            .rt
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next.clone();
        self.rt.node.update(next);
        if rejoin {
            self.share();
            tracing::info!(event = "sharing_role_updated", "本机共享状态已更新");
        } else {
            self.tick();
        }
        Ok(())
    }
    fn tick(&mut self) {
        if self.center.as_ref().is_some_and(|c| c.role.ended()) {
            self.detach();
            self.center = None;
            tracing::error!(event = "sharing_listener_stopped", "共享中心监听意外中止");
            self.center_status = "共享中心监听意外中止".into();
            self.share();
        }
        if self.remote.as_ref().is_some_and(Role::ended) {
            self.remote = None;
            self.node_status = Arc::new(Mutex::new("共享连接已停止，请重新开启共享".into()));
        }
        if self.local_retry.is_some_and(|due| Instant::now() >= due) {
            self.local_retry = None;
            self.share();
        } else if let Some((_, generation)) = self.local {
            if !self
                .rt
                .pool
                .heartbeat(generation, self.rt.node.advert(generation))
            {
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
        self.detach();
        self.center = None;
        // 旧代调用可跨重连运行，但后台维护退出前须等实际调用和按需刷新释放。
        let until = Instant::now() + Duration::from_secs(3);
        while !self.rt.node.idle() {
            if Instant::now() >= until {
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
    center_target: impl FnOnce() -> Option<(&'static str, u16)>,
) -> Result<(), String> {
    let c = settings::open(root)?;
    let instance = settings::initialize(&c)?;
    let rt = Arc::new(Runtime::new(
        root,
        settings::stored(&c)?,
        settings::node_id(&c)?,
    )?);
    let mut roles = Roles {
        rt,
        center: None,
        remote: None,
        local: None,
        local_retry: None,
        node_status: Arc::default(),
        center_status: String::new(),
    };
    let center = center_target();
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    if let Some(target) = center {
        roles.start_center(target);
    }
    roles.share();
    let mut report = Instant::now();
    let mut receipt = None;
    while !stop.load(Ordering::Acquire) {
        roles.tick();
        // 操作只执行一次。状态写入或回执暂时失败不能关闭已在工作的角色。
        if receipt.is_none() {
            if let Ok(Some((id, action))) = settings::pending(&c, &instance) {
                let result = match action {
                    settings::Control::Save(config) => roles.change(&c, config),
                    settings::Control::RecheckAddress => {
                        if roles.center.is_none() {
                            if let Some(target) = settings::local_center_target() {
                                roles.start_center(target);
                                if roles.center.is_some() {
                                    roles.detach();
                                    roles.share();
                                }
                            }
                        }
                        Ok(())
                    }
                };
                if let Err(reason) = &result {
                    tracing::warn!(event="sharing_change_failed",%reason,"共享操作未生效");
                }
                receipt = Some((id, result.err().unwrap_or_default()));
                report = Instant::now();
            }
        }
        if Instant::now() >= report {
            if settings::publish(&c, &roles.report()).is_err() {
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
    let service = start_with(root.path().to_owned(), move || {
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

// CS-02：本机中心与远端遵循相同的占用规则，退避期间不抢占已释放的地址。
#[cfg(test)]
#[test]
fn local_share_waits_for_retry_after_ip_conflict() {
    let root = tempfile::tempdir().unwrap();
    let config = Config {
        sharing: true,
        ..Config::default()
    };
    let rt = Arc::new(Runtime::new(root.path(), config, Uuid::new_v4()).unwrap());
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
    };
    let generation = Uuid::new_v4();
    let mut owner = rt.node.advert(generation);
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
    let rt = Arc::new(Runtime::new(root.path(), Config::default(), Uuid::new_v4()).unwrap());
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
    };
    roles.tick();
    roles.tick();
    let report = roles.report();
    assert!(!report.center);
    assert!(report.center_status.contains("监听意外中止"));
    assert_eq!(report.node_status, "未共享");
}
