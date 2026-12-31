//! 固定中心只在本机持有目标地址时启动。网络故障不能中止凭据维护。
use super::{
    day, http, node, scheduler, settings, wire, wire::NodeStatus, Catalog, Config, Endpoint, Event,
    Fault, Job, Ledger, Monitor, Runtime, Uuid,
};
use crate::service_exit::{Intake, Task};
use jchtools_foundation::{background_runtime::{publish, Status}, tool_catalog::CapabilityKey as Key};
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, RwLock,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

pub(crate) struct Service {
    quit: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
pub(crate) fn start(root: PathBuf, intake: Intake) -> Service {
    start_with(root, intake, settings::local_center_target, SystemNetwork)
}

fn start_with(
    root: PathBuf,
    intake: Intake,
    center_target: impl FnMut() -> Option<(&'static str, u16)> + Send + 'static,
    network: impl Network + Send + 'static,
) -> Service {
    let quit = Arc::new(AtomicBool::new(false));
    let stop = quit.clone();
    let worker = thread::Builder::new()
        .name("codeagent-sharing".into())
        .spawn(move || {
            match run(&root, &stop, intake, center_target, network) {
                Err(reason) => {
                    publish(Key::CodeAgentSharing, Status::Failed, Some("共享后台未就绪"));
                    publish(Key::CodeAgentCenter, Status::Failed, Some("共享后台未就绪"));
                    tracing::error!(event="sharing_unavailable",%reason,"共享后台不可用，凭据维护继续");
                }
                Ok(()) => {
                    publish(Key::CodeAgentSharing, Status::Pending, None);
                    publish(Key::CodeAgentCenter, Status::Pending, None);
                }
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
            receipts: wire::Receipts::open(root)?,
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

    pub(super) fn receive_catalog(&self, catalog: Arc<Catalog>) -> Result<settings::Cache, String> {
        let config = self
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !config.sharing || self.stopped.load(Ordering::Acquire) {
            return Err("共享已关闭".into());
        }
        let outcome = settings::cache(&settings::open(&self.root)?, &catalog, true)?;
        if outcome == settings::Cache::Current {
            self.node.catalog(catalog);
        }
        Ok(outcome)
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
        self.retire_with_timeout(pending, Duration::from_secs(3));
    }
    fn retire_with_timeout(self, pending: &mut Vec<JoinHandle<()>>, timeout: Duration) {
        self.stop.store(true, Ordering::Release);
        let end = Instant::now() + timeout;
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
trait Network {
    type Listener: Send + 'static;

    fn bind(&self, target: (&str, u16)) -> io::Result<Self::Listener>;
    fn nonblocking(&self, listener: &Self::Listener) -> io::Result<()>;
    fn listen(listener: Self::Listener, runtime: &Arc<Runtime>, stop: &Arc<AtomicBool>);

    fn join(&self, runtime: Arc<Runtime>, status: Arc<Mutex<NodeStatus>>) -> Result<Role, String>;
}

struct SystemNetwork;

impl Network for SystemNetwork {
    type Listener = TcpListener;

    fn bind(&self, target: (&str, u16)) -> io::Result<Self::Listener> {
        TcpListener::bind(target)
    }

    fn nonblocking(&self, listener: &Self::Listener) -> io::Result<()> {
        listener.set_nonblocking(true)
    }

    fn listen(listener: Self::Listener, runtime: &Arc<Runtime>, stop: &Arc<AtomicBool>) {
        http::listen(listener, runtime, stop);
    }

    fn join(&self, runtime: Arc<Runtime>, status: Arc<Mutex<NodeStatus>>) -> Result<Role, String> {
        Role::launch(move |stop| wire::join(runtime, stop, status, settings::target()))
    }
}

struct Roles<N: Network> {
    rt: Arc<Runtime>,
    network: N,
    center: Option<Center>,
    remote: Option<Role>,
    local: Option<(Uuid, Uuid)>,
    local_retry: Option<Instant>,
    node_status: Arc<Mutex<NodeStatus>>,
    center_status: String,
    role_pending: bool,
    draining: Vec<JoinHandle<()>>,
}
impl<N: Network> Roles<N> {
    fn start_center(&mut self, (host, port): (&'static str, u16)) {
        let operation_id = jchtools_foundation::logging::new_operation_id();
        tracing::info!(event = "sharing_listen_requested", %operation_id, %host, port, "请求启动共享中心监听");
        let listen = self.network.bind((host, port))
            .map_err(|error| {
                tracing::error!(event = "sharing_listen_setup_failed", %operation_id, stage = "bind", kind = ?error.kind(), os_code = error.raw_os_error(), "共享中心监听设置失败");
                error
            })
            .and_then(|socket| {
                self.network.nonblocking(&socket).map_err(|error| {
                    tracing::error!(event = "sharing_listen_setup_failed", %operation_id, stage = "set_nonblocking", kind = ?error.kind(), os_code = error.raw_os_error(), "共享中心监听设置失败");
                    error
                })?;
                Ok(socket)
            })
            .map_err(|error| error.to_string())
            .and_then(|socket| {
                let rt = self.rt.clone();
                Role::launch(move |stop| N::listen(socket, &rt, &stop)).map_err(|error| {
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
            NodeStatus::Disabled
        } else if let Some(center) = &self.center {
            let generation = Uuid::new_v4();
            let advert = self.rt.node.report(generation).advert;
            let id = advert.id;
            let ip = center.host;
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
                NodeStatus::Local { cooldown: 0 }
            } else {
                self.local_retry = Some(Instant::now() + wire::occupied_delay());
                NodeStatus::Occupied
            }
        } else {
            let rt = self.rt.clone();
            let status = Arc::new(Mutex::new(NodeStatus::Connecting));
            self.node_status = status.clone();
            match self.network.join(rt, status) {
                Ok(role) => {
                    self.remote = Some(role);
                    return;
                }
                Err(_) => NodeStatus::Failed("共享连接线程启动失败"),
            }
        };
        self.node_status = Arc::new(Mutex::new(status));
    }
    fn recheck(
        &mut self,
        c: &rusqlite::Connection,
        target: Option<(&'static str, u16)>,
    ) -> Result<(), String> {
        if !self.role_pending
            && self.center.is_some() == target.is_some()
            && (target.is_some() || self.center_status.is_empty())
        {
            return Ok(());
        }
        // 先释放已失效的角色。读取配置或目录失败时，即使监听已撤销也要继续协调。
        self.role_pending = true;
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
        self.role_pending = false;
        tracing::info!(event = "sharing_address_updated", has_address = target.is_some(),
            listening = self.center.is_some(), node_status = %self.node_status().text(), "中心地址复查完成");
        Ok(())
    }

    fn poll_address(
        &mut self,
        c: &rusqlite::Connection,
        target: Option<(&'static str, u16)>,
    ) -> bool {
        // 同一地址上的监听失败不自动重试，地址丢失后旧失败状态不再有效。
        let changed = target.is_some() != (self.center.is_some() || !self.center_status.is_empty());
        if self.role_pending || changed {
            if let Err(reason) = self.recheck(c, target) {
                tracing::warn!(event="sharing_address_check_failed", %reason, has_address = target.is_some(),
                    "中心角色更新失败，下次地址检查时重试");
            }
            return true;
        }
        false
    }

    fn change(
        &mut self,
        c: &rusqlite::Connection,
        config: &Config,
        section: settings::Section,
        target: Option<(&'static str, u16)>,
    ) -> Result<(), String> {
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
            self.node_status = Arc::new(Mutex::new(NodeStatus::Failed(
                "共享连接已停止，请重新开启共享",
            )));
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
    fn publish_runtime(&self, snapshot: &Monitor) {
        let (center, center_reason) = if snapshot.center {
            if snapshot.nodes.iter().any(|node| node.active > 0) { (Status::Working, None) } else { (Status::Ready, None) }
        } else if self.center_status.is_empty() {
            (Status::Disabled, Some("当前机器不持有固定中心地址"))
        } else {
            (Status::Failed, Some("固定中心监听未就绪"))
        };
        publish(Key::CodeAgentCenter, center, center_reason);

        let status = self.node_status();
        let text = status.text();
        let (mut node, node_reason) = status.runtime(&text);
        // 断线重连时旧连接仍可能有已受理的调用，不能用连接状态掩盖实际工作。
        if snapshot.active > 0 || (snapshot.refreshing && node != Status::Disabled) {
            node = Status::Working;
        }
        publish(Key::CodeAgentSharing, node, node_reason);
    }

    fn node_status(&self) -> NodeStatus {
        if let Some((id, _)) = self.local {
            return NodeStatus::Local {
                cooldown: self.rt.pool.cooldown(id),
            };
        }
        self.node_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn report(&self) -> Monitor {
        let (summary, nodes) = if self.center.is_some() {
            self.rt.pool.rows()
        } else {
            (String::new(), Vec::new())
        };
        let date = day();
        self.rt.receipts.flush();
        self.rt.ledger.retry_local(date);
        let (today, incomplete) = self.rt.ledger.today(date).unwrap_or((0, true));
        let status = self.node_status();
        Monitor {
            center: self.center.is_some(),
            center_status: self.center_status.clone(),
            node_status: status.text().into_owned(),
            model_states: self.rt.node.states(),
            catalog_changed: false,
            catalog_ws_revision: 0,
            catalog_ws_online: status.catalog_online(),
            active: self.rt.node.active(),
            refreshing: self.rt.node.refreshing(),
            today,
            incomplete,
            summary,
            nodes,
        }
    }
}
impl<N: Network> Drop for Roles<N> {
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
        // 排空中的旧连接也可能收到最终用量；只补写本地记录，不联网或重放请求。
        self.rt.receipts.flush();
        self.rt.ledger.retry_local(day());
    }
}
fn run(
    root: &Path,
    stop: &AtomicBool,
    intake: Intake,
    mut center_target: impl FnMut() -> Option<(&'static str, u16)>,
    network: impl Network,
) -> Result<(), String> {
    let (c, instance, center, rt) = loop {
        if stop.load(Ordering::Acquire) || intake.stopping() {
            return Ok(());
        }
        let attempt = (|| -> Result<_, String> {
            let c = settings::open(root)?;
            let instance = settings::initialize(&c)?;
            let center = center_target();
            let rt = Arc::new(Runtime::new(
                root,
                settings::stored_for(&c, center.is_some())?,
                settings::node_id(&c)?,
                intake.clone(),
            )?);
            if let Some(target) = center {
                rt.publish_catalog(settings::center_catalog(&c, &rt.config())?);
                return Ok((c, instance, Some(target), rt));
            }
            Ok((c, instance, None, rt))
        })();
        match attempt {
            Ok(value) => break value,
            Err(reason) => {
                publish(Key::CodeAgentSharing, Status::Failed, Some("共享后台未就绪"));
                publish(Key::CodeAgentCenter, Status::Failed, Some("共享后台未就绪"));
                tracing::error!(event = "sharing_unavailable", %reason,
                    retry_ms = 5000, "共享后台初始化失败，稍后重试");
                for _ in 0..50 {
                    if stop.load(Ordering::Acquire) || intake.stopping() {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    };
    let mut roles = Roles {
        rt,
        network,
        center: None,
        remote: None,
        local: None,
        local_retry: None,
        node_status: Arc::default(),
        center_status: String::new(),
        role_pending: false,
        draining: Vec::new(),
    };
    if stop.load(Ordering::Acquire) || roles.rt.node.intake.stopping() {
        return Ok(());
    }
    if let Some(target) = center {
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
            if roles.poll_address(&c, center_target()) {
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
                        roles.change(&c, &config, settings::Section::All, center_target())
                    }
                    settings::Control::Update(config, section) => {
                        roles.change(&c, &config, section, center_target())
                    }
                    settings::Control::Probe(model, request_id) => {
                        if probe.is_some() {
                            Err("本机测试正在进行".into())
                        } else if !settings::stored_for(&c, center_target().is_some())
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
            roles.publish_runtime(&snapshot);
            snapshot.catalog_changed = settings::changed(&c);
            snapshot.catalog_ws_revision = settings::ws_revision(&c);
            if settings::publish(&c, snapshot).is_err() {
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
fn run_loop_publishes_monitor_and_processes_controls_without_center() {
    let root = tempfile::tempdir().unwrap();
    let store = settings::open(root.path()).unwrap();
    let service = start_with(
        root.path().to_owned(),
        Intake::default(),
        || None,
        tests::MemoryNetwork::default(),
    );
    let until = Instant::now() + Duration::from_secs(5);
    let read_monitor = |store: &rusqlite::Connection| -> Option<Monitor> {
        let json = store
            .query_row("SELECT v FROM settings WHERE k='monitor'", [], |row| {
                row.get::<_, String>(0)
            })
            .ok()?;
        let (_, value): (i64, Monitor) = serde_json::from_str(&json).ok()?;
        Some(value)
    };
    let report = loop {
        if let Some(report) = read_monitor(&store) {
            break report;
        }
        assert!(Instant::now() < until, "等待监控快照超时");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(!report.center);
    assert_eq!(report.node_status, "未共享");

    let instance: String = store
        .query_row("SELECT v FROM settings WHERE k='instance'", [], |row| {
            row.get(0)
        })
        .unwrap();
    let send_control = |action: &settings::Control| {
        store
            .execute(
                "INSERT INTO controls(instance,action,expires) VALUES(?1,?2,unixepoch()+10)",
                rusqlite::params![instance, serde_json::to_string(action).unwrap()],
            )
            .unwrap();
        store.last_insert_rowid()
    };
    let wait_result = |store: &rusqlite::Connection, id: i64| {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let done: bool = store
                .query_row(
                    "SELECT result IS NOT NULL FROM controls WHERE id=?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap_or(false);
            if done {
                break;
            }
            assert!(Instant::now() < until, "等待控制回执超时");
            thread::sleep(Duration::from_millis(10));
        }
    };

    let recheck = send_control(&settings::Control::RecheckAddress);
    wait_result(&store, recheck);
    drop(service);
}

#[cfg(test)]
#[test]
fn recheck_relinquishes_center_role_without_listener() {
    let root = tempfile::tempdir().unwrap();
    let store = settings::open(root.path()).unwrap();
    let rt = Arc::new(
        Runtime::new(
            root.path(),
            Config {
                sharing: true,
                ..Config::default()
            },
            Uuid::new_v4(),
            Intake::default(),
        )
        .unwrap(),
    );
    let fake_center = || {
        Role::launch(|stop| {
            while !stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
        })
        .unwrap()
    };
    let mut roles = Roles {
        rt,
        network: tests::MemoryNetwork::default(),
        center: Some(Center {
            role: fake_center(),
            host: "127.0.0.1",
        }),
        remote: None,
        local: None,
        local_retry: None,
        node_status: Arc::default(),
        center_status: "正在监听 127.0.0.1:8317".into(),
        role_pending: false,
        draining: Vec::new(),
    };
    // 已是中心时复查同一目标直接返回，不重新绑定监听。
    roles.recheck(&store, Some(("127.0.0.1", 8317))).unwrap();
    assert!(roles.center.is_some());
    roles.recheck(&store, None).unwrap();
    assert!(roles.center.is_none());
    let report = roles.report();
    assert!(!report.center);
    assert_eq!(report.node_status, "未共享");
}

#[cfg(test)]
#[test]
fn runtime_receive_catalog_requires_sharing() {
    let root = tempfile::tempdir().unwrap();
    let config = Config {
        sharing: true,
        ..Config::default()
    };
    let rt =
        Arc::new(Runtime::new(root.path(), config, Uuid::new_v4(), Intake::default()).unwrap());
    let catalog = Catalog::default().updated(&Config::default());
    rt.receive_catalog(Arc::new(catalog.clone())).unwrap();
    let stored = settings::stored_for(&settings::open(root.path()).unwrap(), false).unwrap();
    assert_eq!(stored.models, catalog.models);
    let mut next = catalog.clone();
    next.serial += 1;
    rt.publish_catalog(next.clone());
    assert_eq!(*rt.catalog(), next);

    let closed = Arc::new(
        Runtime::new(
            root.path(),
            Config::default(),
            Uuid::new_v4(),
            Intake::default(),
        )
        .unwrap(),
    );
    assert!(closed.receive_catalog(Arc::new(catalog)).is_err());
}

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
        network: tests::MemoryNetwork::default(),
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
        role_pending: false,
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
        network: tests::MemoryNetwork::default(),
        center: Some(Center {
            role,
            host: "127.0.0.1",
        }),
        remote: None,
        local: None,
        local_retry: None,
        node_status: Arc::default(),
        center_status: String::new(),
        role_pending: false,
        draining: Vec::new(),
    };
    roles.tick();
    roles.tick();
    let report = roles.report();
    assert!(!report.center);
    assert!(report.center_status.contains("监听意外中止"));
    assert_eq!(report.node_status, "未共享");
}
