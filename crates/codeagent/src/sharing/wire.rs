//! 中心与共享节点的 WS 协议。网络线程只推进帧；模型执行和下游消费各自独立。

#[cfg(test)]
mod tests;
pub(super) mod websocket;

use super::{
    settings::Cache, transport, Advert, Catalog, Endpoint, Event, Fault, Job, Report, Runtime, Totals,
};
use super::ledger::pending::Pending;
use crate::service_exit::{Intake, Task, Work};
use jchtools_foundation::background_runtime::Status;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;
use websocket::ConnStream;
use websocket::{Packet, WebSocket, HANDSHAKE};

pub(super) const IP_OCCUPIED: &str = "当前 IP 已有共享节点在线，24～30 秒后自动重连";

#[derive(Clone, Default)]
pub(super) enum NodeStatus {
    #[default]
    Disabled,
    Connecting,
    Connected {
        cooldown: u64,
        catalog_online: bool,
    },
    Local {
        cooldown: u64,
    },
    Occupied,
    Retrying(String),
    Failed(&'static str),
}

impl NodeStatus {
    pub(super) fn text(&self) -> Cow<'_, str> {
        match self {
            Self::Connected { cooldown, .. } | Self::Local { cooldown } if *cooldown > 0 => {
                format!("冷却剩余 {cooldown} 秒").into()
            }
            Self::Disabled => "未共享".into(),
            Self::Connecting => "正在连接中心…".into(),
            Self::Connected { .. } => "已连接中心".into(),
            Self::Local { .. } => "已接入本机中心".into(),
            Self::Occupied => IP_OCCUPIED.into(),
            Self::Retrying(reason) => reason.as_str().into(),
            Self::Failed(reason) => (*reason).into(),
        }
    }

    pub(super) fn runtime<'a>(&self, text: &'a str) -> (Status, Option<&'a str>) {
        match self {
            Self::Disabled => (Status::Disabled, Some("未开启共享节点")),
            Self::Connecting => (Status::Starting, Some(text)),
            Self::Connected { cooldown, .. } | Self::Local { cooldown } => {
                (Status::Ready, (*cooldown > 0).then_some(text))
            }
            Self::Occupied | Self::Retrying(_) | Self::Failed(_) => (Status::Failed, Some(text)),
        }
    }

    pub(super) fn catalog_online(&self) -> bool {
        matches!(
            self,
            Self::Connected {
                catalog_online: true,
                ..
            }
        )
    }
}

#[derive(Debug, PartialEq)]
struct IpOccupied;

const LEASE: Duration = Duration::from_secs(30);
const HEARTBEAT: Duration = Duration::from_secs(10);
const CHECK: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(5);
const WINDOW: usize = 4;
const MAX_CALLS: usize = 64;
const RECEIPT_RETRY: Duration = Duration::from_secs(1);

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
enum ToNode<'a> {
    Registered,
    Catalog(Cow<'a, Catalog>),
    IpOccupied,
    Heartbeat,
    Cooling(u64),
    Dispatch(Job),
    Credit { attempt: Uuid, count: usize },
    Cancel(Uuid),
    UsageAck(Uuid),
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
enum ToCenter<'a> {
    Register(Advert),
    Heartbeat(Advert),
    Report(Cow<'a, Report>),
    Leave,
    Reply {
        attempt: Uuid,
        event: Event,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway: Option<transport::ConnectFault>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_limit: Option<super::InputLimit>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_day: Option<i32>,
    },
    Rejected {
        attempt: Uuid,
        fault: Fault,
    },
    LateUsage {
        attempt: Uuid,
        totals: Totals,
    },
}

// 旧中心仍能识别 Offline 和 Invalid，新中心从可选字段恢复具体原因。
impl ToCenter<'_> {
    fn reply(attempt: Uuid, mut event: Event) -> Self {
        let mut gateway = None;
        let mut input_limit = None;
        let start_day = if let Event::StartedOn(day) = event {
            event = Event::Started;
            Some(day)
        } else {
            None
        };
        if let Event::Finished(_, Some(fault)) = &mut event {
            match *fault {
                Fault::Gateway(detail) => {
                    gateway = Some(detail);
                    *fault = Fault::Offline;
                }
                Fault::TooLarge(limit) => {
                    input_limit = Some(limit);
                    *fault = Fault::Invalid;
                }
                _ => (),
            }
        }
        Self::Reply {
            attempt,
            event,
            gateway,
            input_limit,
            start_day,
        }
    }
}

struct Protocol<S: ConnStream> {
    ws: WebSocket<S>,
    ping: Option<Vec<u8>>,
}

impl<S: ConnStream> Protocol<S> {
    fn new(ws: WebSocket<S>) -> Self {
        Self { ws, ping: None }
    }

    fn send(&mut self, message: impl Serialize) -> Result<(), Fault> {
        self.ws.send(&message)
    }

    fn recv<T: DeserializeOwned>(&mut self) -> Result<(Option<T>, bool), Fault> {
        match self.ws.recv()? {
            None => Ok((None, false)),
            Some(Packet::Data(message)) => Ok((Some(message), true)),
            Some(Packet::Ping(bytes)) => {
                self.ping = Some(bytes);
                Ok((None, true))
            }
            Some(Packet::Close) => Err(Fault::Offline),
        }
    }

    fn flush(&mut self) -> Result<bool, Fault> {
        let progressed = self.ws.flush()?;
        if self.ws.ready() {
            if let Some(payload) = self.ping.take() {
                self.ws.pong(&payload)?;
                return Ok(true);
            }
        }
        Ok(progressed)
    }

    fn expect<T: DeserializeOwned>(&mut self, stop: &dyn Fn() -> bool) -> Result<T, Fault> {
        let deadline = Instant::now() + HANDSHAKE;
        while !stop() && Instant::now() < deadline {
            let sent = self.flush()?;
            let (message, read) = self.recv()?;
            if let Some(message) = message {
                return Ok(message);
            }
            if !sent && !read {
                thread::sleep(POLL);
            }
        }
        Err(Fault::Timeout)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn stopped(stop: &AtomicBool, rt: &Runtime) -> bool {
    stop.load(Relaxed) || rt.stopped.load(Relaxed)
}

struct Link {
    generation: Uuid,
    stage: Cell<&'static str>,
}

impl Link {
    fn new(stage: &'static str) -> Self {
        Self {
            generation: Uuid::new_v4(),
            stage: Cell::new(stage),
        }
    }
}

fn connection_reason(fault: Fault) -> &'static str {
    match fault {
        Fault::Offline => "peer_disconnected",
        Fault::Broken => "protocol_error",
        Fault::Timeout => "timeout",
        _ => "connection_failed",
    }
}

#[derive(Default)]
struct RemoteState {
    runs: HashMap<Uuid, RemoteRun>,
    pending: VecDeque<Uuid>,
    prefer_dispatch: bool,
    closed: bool,
}

type Reply = Result<Event, Fault>;

struct RemoteRun {
    job: Option<Job>,
    deadline: Instant,
    events: SyncSender<Reply>,
    credit: usize,
    used: usize,
    cancelled: bool,
    started: bool,
    correctable_day: Option<i32>,
}

#[derive(Default)]
struct RemoteEndpoint(Mutex<RemoteState>);

impl RemoteEndpoint {
    fn submit(&self, job: Job) -> Result<Receiver<Reply>, Fault> {
        let mut state = lock(&self.0);
        if state.closed {
            return Err(Fault::Offline);
        }
        if state.runs.len() >= MAX_CALLS {
            return Err(Fault::Busy);
        }
        let attempt = job.attempt;
        let deadline =
            Instant::now() + Duration::from_millis(job.remaining_ms).min(super::REQUEST_LIMIT);
        let (events, rx) = mpsc::sync_channel(WINDOW);
        state.runs.insert(
            attempt,
            RemoteRun {
                job: Some(job),
                deadline,
                events,
                credit: 0,
                used: 0,
                cancelled: false,
                started: false,
                correctable_day: None,
            },
        );
        state.pending.push_back(attempt);
        Ok(rx)
    }

    fn cancel(&self, attempt: Uuid) {
        let mut state = lock(&self.0);
        if let Some(run) = state.runs.get_mut(&attempt) {
            if run.job.is_some() {
                state.runs.remove(&attempt);
                state.pending.retain(|id| *id != attempt);
            } else {
                run.cancelled = true;
            }
        }
    }

    fn close(&self) {
        let mut state = lock(&self.0);
        state.closed = true;
        state.runs.clear();
        state.pending.clear();
    }

    fn next_command(&self) -> Option<ToNode<'static>> {
        let mut state = lock(&self.0);
        if let Some((&attempt, _)) = state.runs.iter().find(|(_, run)| run.cancelled) {
            state.runs.remove(&attempt);
            return Some(ToNode::Cancel(attempt));
        }
        let prefer_dispatch = state.prefer_dispatch;
        state.prefer_dispatch = !prefer_dispatch;
        if prefer_dispatch {
            Self::dispatch(&mut state).or_else(|| Self::credit(&mut state))
        } else {
            Self::credit(&mut state).or_else(|| Self::dispatch(&mut state))
        }
    }

    fn credit(state: &mut RemoteState) -> Option<ToNode<'static>> {
        let (&attempt, run) = state.runs.iter_mut().find(|(_, run)| run.credit > 0)?;
        let count = std::mem::take(&mut run.credit);
        run.used -= count;
        Some(ToNode::Credit { attempt, count })
    }

    fn dispatch(state: &mut RemoteState) -> Option<ToNode<'static>> {
        let attempt = state.pending.pop_front()?;
        let run = state.runs.get_mut(&attempt)?;
        let mut job = run.job.take()?;
        job.remaining_ms = u64::try_from(
            run.deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(0);
        Some(ToNode::Dispatch(job))
    }

    fn send_command<S: ConnStream>(
        &self,
        session: &mut Protocol<S>,
        message: ToNode<'_>,
    ) -> Result<(), Fault> {
        let ToNode::Dispatch(job) = &message else {
            return session.send(message);
        };
        let attempt = job.attempt;
        match session.send(&message) {
            Err(fault @ Fault::TooLarge(_)) => {
                tracing::warn!(event = "sharing_dispatch_too_large", %attempt, request = %job.request, "分派超过传输上限，仅拒绝当前请求");
                self.reply(attempt, Err(fault))
            }
            Ok(()) => {
                tracing::debug!(event = "sharing_dispatch_sent", %attempt, remaining_ms = job.remaining_ms, "分派节点任务");
                Ok(())
            }
            Err(fault) => Err(fault),
        }
    }

    fn reply(&self, attempt: Uuid, reply: Reply) -> Result<(), Fault> {
        let mut state = lock(&self.0);
        let Some(run) = state
            .runs
            .get_mut(&attempt)
            .filter(|r| !r.cancelled && r.job.is_none())
        else {
            return Ok(());
        };
        match &reply {
            Ok(event @ (Event::Started | Event::StartedOn(_))) if !run.started => {
                run.started = true;
                if let Event::StartedOn(day) = event {
                    run.correctable_day = Some(*day);
                }
            }
            Ok(Event::StartedOn(day)) if run.correctable_day.is_some_and(|old| old != *day) => {
                // 仍走原有流控确认；只放行一次跨日更正，中心负责核准日期。
                run.correctable_day = None;
            }
            Ok(Event::Started | Event::StartedOn(_)) => return Ok(()),
            Ok(Event::Chunk(_) | Event::Usage(_) | Event::Refreshing) if !run.started => {
                return Err(Fault::Broken)
            }
            Err(_) if run.started => return Err(Fault::Broken),
            _ => run.correctable_day = None,
        }
        if run.used == WINDOW {
            return Err(Fault::Broken);
        }
        run.used += 1;
        if matches!(reply, Ok(Event::Finished(..)) | Err(_)) {
            if let Some(run) = state.runs.remove(&attempt) {
                let _ = run.events.try_send(reply);
            }
        } else {
            match run.events.try_send(reply) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => (),
                Err(TrySendError::Full(_)) => return Err(Fault::Broken),
            }
        }
        Ok(())
    }
}

struct RemoteCancellation<'a>(&'a RemoteEndpoint, Uuid);

impl Drop for RemoteCancellation<'_> {
    fn drop(&mut self) {
        self.0.cancel(self.1);
    }
}

impl Endpoint for RemoteEndpoint {
    fn execute(
        &self,
        job: Job,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault> {
        if cancel() {
            return Err(Fault::Cancelled);
        }
        let attempt = job.attempt;
        let rx = self.submit(job)?;
        let _cancellation = RemoteCancellation(self, attempt);
        let account_after_cancel = |emit: &mut dyn FnMut(Event) -> bool| {
            self.cancel(attempt);
            for message in rx.try_iter() {
                if let Ok(event @ (
                    Event::Started
                    | Event::StartedOn(_)
                    | Event::Usage(_)
                    | Event::Finished(_, Some(Fault::TooLarge(_) | Fault::Rate(_) | Fault::Quota(_)))
                    | Event::Finished(super::Sample { retry_after: Some(_), .. }, _)
                    | Event::Finished(super::Sample { not_sent: true, .. }, Some(Fault::Offline))
                    | Event::Finished(_, Some(Fault::Limited))
                )) = message {
                    let _ = emit(event);
                }
            }
            Err(Fault::Cancelled)
        };
        loop {
            if cancel() {
                return account_after_cancel(emit);
            }
            match rx.recv_timeout(POLL) {
                Ok(Ok(event)) => {
                    let finished = matches!(event, Event::Finished(..));
                    if !emit(event) {
                        return account_after_cancel(emit);
                    }
                    if finished {
                        return Ok(());
                    }
                    if let Some(run) = lock(&self.0).runs.get_mut(&attempt) {
                        run.credit += 1;
                    }
                }
                Ok(Err(fault)) => return Err(fault),
                Err(RecvTimeoutError::Disconnected) => return Err(Fault::Offline),
                Err(RecvTimeoutError::Timeout) => (),
            }
        }
    }
}

#[allow(clippy::needless_pass_by_value)] // 拥有该连接线程的运行时及停止信号引用。
pub(super) fn serve<S: ConnStream>(
    rt: Arc<Runtime>,
    stop: Arc<AtomicBool>,
    stream: S,
    headers: &[httparse::Header<'_>],
    ip: &str,
) {
    let operation_id = jchtools_foundation::logging::new_operation_id();
    let span = jchtools_foundation::logging::operation_span_with_id(
        "codeagent",
        "sharing_websocket",
        &operation_id,
    );
    let _entered = span.enter();
    let started = Instant::now();
    let link = Link::new("websocket_upgrade");
    let generation = link.generation;
    tracing::debug!(event = "sharing_websocket_accepted", %ip, %generation, protocol = "ws", path = "/internal/nodes", "收到共享节点连接");
    let ws = match websocket::server(stream, headers) {
        Ok(ws) => ws,
        Err(fault) => {
            tracing::warn!(event = "sharing_websocket_handshake_failed", %ip, %generation, stage = link.stage.get(), reason = connection_reason(fault), ?fault, elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "共享节点握手失败");
            return;
        }
    };
    let login = websocket::read_login(headers);
    let mut session = Protocol::new(ws);
    let stop = || stopped(&stop, &rt);
    link.stage.set("registration");
    let (reason, fault) = match center_session(&mut session, &link, &rt, ip, &login, &stop) {
        Ok(reason) => (reason, None),
        Err(fault) if stop() => ("role_stopped", Some(fault)),
        Err(fault) => (connection_reason(fault), Some(fault)),
    };
    session.ws.close();
    tracing::info!(event = "sharing_websocket_closed", %ip, %generation, stage = link.stage.get(), reason, ?fault, elapsed_ms = jchtools_foundation::logging::elapsed_ms(started), "共享节点连接关闭");
}

struct Registration<'a> {
    pool: &'a super::scheduler::Pool,
    id: Uuid,
    generation: Uuid,
    endpoint: Arc<RemoteEndpoint>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        tracing::info!(event = "sharing_node_disconnected", node_id = %self.id, generation = %self.generation, "节点已断开");
        self.pool.disconnect(self.id, self.generation);
        self.endpoint.close();
    }
}

fn center_session<S: ConnStream>(
    session: &mut Protocol<S>,
    link: &Link,
    rt: &Runtime,
    ip: &str,
    login: &str,
    stop: &dyn Fn() -> bool,
) -> Result<&'static str, Fault> {
    let pool = &rt.pool;
    let catalogs = session.ws.catalogs();
    let ToCenter::Register(advert) = session.expect(stop)? else {
        return Err(Fault::Broken);
    };
    let id = advert.id;
    let generation = link.generation;
    let endpoint = Arc::new(RemoteEndpoint::default());
    tracing::debug!(event = "sharing_node_registration_requested", node_id = %id, %generation, %ip, %login, "收到节点注册");
    if !pool.register(generation, advert, ip, login, endpoint.clone()) {
        tracing::warn!(event = "sharing_node_registration_rejected", node_id = %id, %generation, %ip, reason = "ip_occupied", "节点注册被拒绝");
        session.send(ToNode::IpOccupied)?;
        let deadline = Instant::now() + HANDSHAKE;
        while !session.ws.ready() && !stop() && Instant::now() < deadline {
            if !session.flush()? {
                thread::sleep(POLL);
            }
        }
        return Ok("ip_occupied");
    }
    let _registration = Registration {
        pool,
        id,
        generation,
        endpoint: endpoint.clone(),
    };
    if !catalogs && !pool.legacy(generation, id) {
        return Ok("lease_expired_or_replaced");
    }
    session.send(ToNode::Registered)?;
    link.stage.set("session");
    tracing::info!(event = "sharing_node_registered", node_id = %id, %generation, %ip, catalogs, "节点注册成功");
    let mut heartbeat = !catalogs;
    let mut cooldown = 0;
    let mut next_status = Instant::now();
    let mut last_catalog = None;
    let mut next_catalog = next_status;
    let mut acks = VecDeque::new();
    while !stop() && pool.current(id, generation) {
        let mut progress = session.flush()?;
        let (message, read) = if acks.len() < MAX_CALLS {
            session.recv()?
        } else {
            (None, false)
        };
        progress |= read;
        if let Some(message) = message {
            match message {
                ToCenter::Heartbeat(advert) if !catalogs => {
                    if !pool.heartbeat(generation, advert) {
                        return Ok("lease_expired_or_replaced");
                    }
                    heartbeat = true;
                }
                ToCenter::Report(report) if catalogs && report.advert.id == id => {
                    tracing::debug!(event = "sharing_model_report_received", node_id = %id, %generation, revision = report.revision, qualified = report.advert.models.len(), "收到节点模型资格报告");
                    if !pool.report(generation, report.into_owned()) {
                        return Ok("lease_expired_or_replaced");
                    }
                    heartbeat = true;
                }
                ToCenter::Reply {
                    attempt,
                    mut event,
                    gateway,
                    input_limit,
                    start_day,
                } => {
                    if let (Event::Started, Some(day)) = (&event, start_day) {
                        event = Event::StartedOn(day);
                    }
                    if let (Event::Finished(_, Some(fault @ Fault::Invalid)), Some(limit)) =
                        (&mut event, input_limit)
                    {
                        *fault = Fault::TooLarge(limit);
                    }
                    if let (Event::Finished(_, Some(fault @ Fault::Offline)), Some(detail)) =
                        (&mut event, gateway)
                    {
                        *fault = Fault::Gateway(detail);
                    }
                    endpoint.reply(attempt, Ok(event))?;
                }
                ToCenter::Rejected { attempt, fault } => endpoint.reply(attempt, Err(fault))?,
                ToCenter::Leave => return Ok("node_left"),
                ToCenter::LateUsage { attempt, totals } => {
                    if rt.ledger.settle(attempt, id, totals).is_ok() {
                        acks.push_back(attempt);
                    }
                }
                ToCenter::Register(_) | ToCenter::Heartbeat(_) | ToCenter::Report(_) => {
                    return Err(Fault::Broken)
                }
            }
        }
        if session.ws.ready() {
            if catalogs && Instant::now() >= next_catalog {
                let catalog = rt.catalog();
                next_catalog = Instant::now() + CHECK;
                if last_catalog
                    .as_ref()
                    .is_none_or(|last| !Arc::ptr_eq(last, &catalog))
                {
                    tracing::info!(event = "sharing_model_catalog_sent", node_id = %id, %generation, models = catalog.models.len(), "下发中心模型目录");
                    session.send(ToNode::Catalog(Cow::Borrowed(&catalog)))?;
                    last_catalog = Some(catalog);
                    continue;
                }
            }
            // 复用共享连接，仅在冷却变化时额外通知，普通首页无需轮询中心。
            if heartbeat || Instant::now() >= next_status {
                let remaining = pool.cooldown(id);
                heartbeat |= remaining != cooldown;
                cooldown = remaining;
                next_status = Instant::now() + CHECK;
            }
            let message = if std::mem::take(&mut heartbeat) {
                Some(if cooldown == 0 {
                    ToNode::Heartbeat
                } else {
                    ToNode::Cooling(cooldown)
                })
            } else if let Some(attempt) = acks.pop_front() {
                Some(ToNode::UsageAck(attempt))
            } else {
                endpoint.next_command()
            };
            if let Some(message) = message {
                endpoint.send_command(session, message)?;
                progress = true;
            }
        }
        if !progress {
            thread::sleep(POLL);
        }
    }
    Ok(if stop() {
        "role_stopped"
    } else {
        "lease_expired_or_replaced"
    })
}

pub(super) struct Receipts(Mutex<Pending>);

impl Receipts {
    pub(super) fn open(root: &std::path::Path) -> Result<Arc<Self>, String> {
        Ok(Arc::new(Self(Mutex::new(Pending::open(root, true)?))))
    }

    pub(super) fn flush(&self) {
        lock(&self.0).flush();
    }

    pub(super) fn save(&self, attempt: Uuid, totals: Totals) {
        // 接收端依据当前注册的稳定节点身份校验尝试归属。
        lock(&self.0).save(attempt, Uuid::nil(), totals);
    }

    fn ack(&self, attempt: Uuid) {
        lock(&self.0).ack(attempt);
    }

    fn next(&self, generation: Uuid, now: Instant) -> Option<ToCenter<'static>> {
        let mut pending = lock(&self.0);
        let index = pending.entries.iter().position(|receipt| {
            receipt.sent.is_none_or(|(sent_gen, sent_at)| {
                sent_gen != generation || now.saturating_duration_since(sent_at) >= RECEIPT_RETRY
            })
        })?;
        pending.persist(index);
        // 已发项轮转到队尾，防止排在重试周期之后的用量一直无法发出。
        let mut receipt = pending.entries.remove(index)?;
        receipt.sent = Some((generation, now));
        pending.entries.push_back(receipt);
        let receipt = pending.entries.back()?;
        Some(ToCenter::LateUsage {
            attempt: receipt.attempt,
            totals: receipt.totals,
        })
    }
}

struct LocalRun {
    rx: Receiver<Reply>,
    stop: Arc<AtomicBool>,
    credit: Arc<AtomicUsize>,
}

impl Drop for LocalRun {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

fn take_credit(credit: &AtomicUsize, cancelled: &dyn Fn() -> bool) -> bool {
    loop {
        if cancelled() {
            return false;
        }
        if credit
            .try_update(Relaxed, Relaxed, |count| count.checked_sub(1))
            .is_ok()
        {
            return true;
        }
        thread::sleep(POLL);
    }
}

fn launch(
    job: Job,
    endpoint: Arc<dyn Endpoint>,
    receipts: Arc<Receipts>,
    work: Work,
) -> Result<LocalRun, Fault> {
    let attempt = job.attempt;
    let deadline =
        Instant::now() + Duration::from_millis(job.remaining_ms).min(super::REQUEST_LIMIT);
    let (tx, rx) = mpsc::sync_channel(WINDOW);
    let stop = Arc::new(AtomicBool::new(false));
    let credit = Arc::new(AtomicUsize::new(WINDOW));
    let (worker_stop, worker_credit) = (Arc::clone(&stop), Arc::clone(&credit));
    let _worker = thread::Builder::new()
        .name("codeagent-shared-call".into())
        .spawn(move || {
            let _work = work;
            let cancelled = || worker_stop.load(Relaxed) || Instant::now() >= deadline;
            let mut started = false;
            let send =
                |reply| take_credit(&worker_credit, &cancelled) && tx.try_send(reply).is_ok();
            let result = endpoint.execute(
                job,
                &mut |event| {
                    match event {
                        Event::Started | Event::StartedOn(_) | Event::Refreshing => {
                            started |= matches!(event, Event::Started | Event::StartedOn(_));
                            if !send(Ok(event)) {
                                return false;
                            }
                            // 写出 POST、触发刷新前，先等中心消费确认，避免失联后漏记尝试，
                            // 或在已提交响应、取消、超时时执行不应发生的刷新。
                            while worker_credit.load(Relaxed) < WINDOW {
                                if cancelled() {
                                    return false;
                                }
                                thread::sleep(POLL);
                            }
                            !cancelled()
                        }
                        Event::Usage(totals) => {
                            receipts.save(attempt, totals);
                            send(Ok(Event::Usage(totals)))
                        }
                        _ => send(Ok(event)),
                    }
                },
                &cancelled,
            );
            if let Err(fault) = result {
                let reply = if started {
                    Ok(Event::Finished(super::Sample::default(), Some(fault)))
                } else {
                    Err(fault)
                };
                let _ = send(reply);
            }
        })
        .map_err(|_| Fault::Busy)?;
    Ok(LocalRun { rx, stop, credit })
}

#[derive(Default)]
struct LocalCalls {
    runs: HashMap<Uuid, LocalRun>,
    order: VecDeque<Uuid>,
}

impl LocalCalls {
    fn remove(&mut self, attempt: Uuid) {
        self.runs.remove(&attempt);
        self.order.retain(|id| *id != attempt);
    }

    fn receive(
        &mut self,
        message: ToNode<'static>,
        endpoint: &Arc<dyn Endpoint>,
        receipts: &Arc<Receipts>,
        intake: &Intake,
    ) -> Result<Option<ToCenter<'static>>, Fault> {
        match message {
            ToNode::Dispatch(job) => {
                let attempt = job.attempt;
                tracing::debug!(event = "sharing_dispatch_received", %attempt, remaining_ms = job.remaining_ms, "收到节点任务");
                let run = if self.runs.len() >= MAX_CALLS {
                    Err(Fault::Busy)
                } else if job.remaining_ms == 0 {
                    Err(Fault::Deadline)
                } else if let Some(work) = intake.start(Task::Node) {
                    launch(job, endpoint.clone(), Arc::clone(receipts), work)
                } else {
                    Err(Fault::Offline)
                };
                match run {
                    Ok(run) => {
                        self.runs.insert(attempt, run);
                        self.order.push_back(attempt);
                    }
                    Err(fault) => {
                        tracing::warn!(event = "sharing_dispatch_rejected", %attempt, ?fault, "节点任务被拒绝");
                        return Ok(Some(ToCenter::Rejected { attempt, fault }));
                    }
                }
            }
            ToNode::Credit { attempt, count } => {
                if let Some(run) = self.runs.get(&attempt) {
                    run.credit
                        .try_update(Relaxed, Relaxed, |value| {
                            value.checked_add(count).filter(|total| *total <= WINDOW)
                        })
                        .map_err(|_| Fault::Broken)?;
                }
            }
            ToNode::Cancel(attempt) => self.remove(attempt),
            ToNode::UsageAck(attempt) => receipts.ack(attempt),
            ToNode::Heartbeat | ToNode::Cooling(_) => (),
            ToNode::Registered | ToNode::IpOccupied | ToNode::Catalog(_) => {
                return Err(Fault::Broken)
            }
        }
        Ok(None)
    }

    fn reply(&mut self) -> Option<ToCenter<'static>> {
        for _ in 0..self.order.len() {
            let attempt = self.order.pop_front()?;
            let run = self.runs.get(&attempt)?;
            match run.rx.try_recv() {
                Ok(Ok(event)) => {
                    if matches!(event, Event::Finished(..)) {
                        tracing::info!(event = "sharing_dispatch_finished", %attempt, "节点任务结束");
                        self.runs.remove(&attempt);
                    } else {
                        self.order.push_back(attempt);
                    }
                    return Some(ToCenter::reply(attempt, event));
                }
                Ok(Err(fault)) => {
                    tracing::warn!(event = "sharing_dispatch_failed", %attempt, ?fault, "节点任务失败");
                    self.runs.remove(&attempt);
                    return Some(ToCenter::Rejected { attempt, fault });
                }
                Err(TryRecvError::Empty) => self.order.push_back(attempt),
                Err(TryRecvError::Disconnected) => {
                    tracing::warn!(event = "sharing_dispatch_disconnected", %attempt, "节点任务通道断开");
                    // 已到调用截止时间或任务意外退出；中心不再等待这个执行槽。
                    self.runs.remove(&attempt);
                    return Some(ToCenter::reply(
                        attempt,
                        Event::Finished(super::Sample::default(), Some(Fault::Timeout)),
                    ));
                }
            }
        }
        None
    }
}

fn node_session<S: ConnStream>(
    (ws, link): (WebSocket<S>, &Link),
    endpoint: &dyn Fn(Uuid) -> Arc<dyn Endpoint>,
    node_report: &dyn Fn(Uuid) -> Report,
    receive_catalog: &dyn Fn(Arc<Catalog>) -> Result<Cache, String>,
    active: &dyn Fn() -> bool,
    report: &dyn Fn(u64, bool),
    (receipts, intake): (&Arc<Receipts>, &Intake),
) -> Result<IpOccupied, Fault> {
    // 代次只在各端本地使用：中心区分注册，节点区分执行许可和补报。
    let generation = link.generation;
    let catalogs = ws.catalogs();
    let mut session = Protocol::new(ws);
    let initial = node_report(generation);
    let mut advert = initial.advert;
    // 连接成功还未接收本次目录。旧中心也不能用缓存资格分派任务。
    advert.models.clear();
    let id = advert.id;
    tracing::debug!(event = "sharing_node_registration_sent", node_id = %id, %generation, catalogs, "发送节点注册");
    session.send(ToCenter::Register(advert))?;
    match session.expect(&|| !active())? {
        ToNode::Registered => {
            tracing::info!(event = "sharing_node_registration_accepted", node_id = %id, %generation, catalogs, "节点注册获接受");
        }
        ToNode::IpOccupied => {
            tracing::warn!(event = "sharing_node_registration_occupied", node_id = %id, %generation, "节点地址已占用");
            return Ok(IpOccupied);
        }
        _ => return Err(Fault::Broken),
    }
    link.stage.set("session");
    report(0, false);
    let endpoint = endpoint(generation);
    let mut calls = LocalCalls::default();
    let mut last_renewal = Instant::now();
    let mut next_heartbeat = last_renewal + HEARTBEAT;
    let mut next_check = last_renewal;
    let mut next_receipt = last_renewal;
    let mut last_report = None;
    let mut have_catalog = false;
    let mut cooldown = 0;
    let mut pending = None;
    while active() && last_renewal.elapsed() < LEASE {
        let now = Instant::now();
        let mut progress = session.flush()?;
        if !active() {
            break;
        }
        if pending.is_none() {
            let (message, read) = session.recv()?;
            progress |= read;
            if let Some(message) = message {
                match message {
                    ToNode::Catalog(catalog) if catalogs => {
                        if !active() {
                            break;
                        }
                        let catalog = Arc::new(catalog.into_owned());
                        let models = catalog.models.len();
                        let serial = catalog.serial;
                        match receive_catalog(catalog) {
                            Ok(Cache::Current) => {
                                tracing::info!(event = "sharing_model_catalog_received", %generation, models, serial, "收到中心模型目录");
                                have_catalog = true;
                                next_check = now;
                                report(cooldown, true);
                            }
                            Ok(Cache::Stale) => {
                                tracing::info!(event = "sharing_model_catalog_ignored", %generation, models, serial, "忽略较早的中心模型目录，保留连接");
                            }
                            Err(reason) => {
                                tracing::warn!(event = "sharing_model_catalog_rejected", %generation, models, serial, %reason, "未能接收中心模型目录");
                                return Err(Fault::Broken);
                            }
                        }
                    }
                    ToNode::Heartbeat => {
                        last_renewal = now;
                        cooldown = 0;
                        report(cooldown, have_catalog);
                    }
                    ToNode::Cooling(seconds) => {
                        last_renewal = now;
                        cooldown = seconds;
                        report(cooldown, have_catalog);
                    }
                    ToNode::Dispatch(job) if !have_catalog => {
                        pending = Some(ToCenter::Rejected {
                            attempt: job.attempt,
                            fault: Fault::Offline,
                        });
                    }
                    message => pending = calls.receive(message, &endpoint, receipts, intake)?,
                }
            }
        }
        if session.ws.ready() {
            let mut message = pending.take();
            if message.is_none() && now >= next_receipt {
                message = receipts.next(generation, now);
                next_receipt = now + POLL;
            }
            let message = message.or_else(|| calls.reply());
            let finished = matches!(
                message,
                Some(
                    ToCenter::Reply {
                        event: Event::Finished(..),
                        ..
                    } | ToCenter::Rejected { .. }
                )
            );
            // 同一线程采样和发送：先下发撤销、额度或刷新变化，再让中心处理完成帧。
            if (have_catalog || !catalogs)
                && (now >= next_check || now >= next_heartbeat || finished)
            {
                let mut current = node_report(generation);
                if !catalogs {
                    current.advert.models.clear();
                    current.versions.clear();
                    current.proofs.clear();
                    current.revision = 0;
                }
                next_check = now + CHECK;
                if now >= next_heartbeat || last_report.as_ref() != Some(&current) {
                    next_heartbeat = now + HEARTBEAT;
                    pending = message;
                    if catalogs {
                        tracing::debug!(event = "sharing_model_report_sent", node_id = %id, %generation, revision = current.revision, qualified = current.advert.models.len(), "发送节点模型资格报告");
                        session.send(ToCenter::Report(Cow::Borrowed(&current)))?;
                    } else {
                        session.send(ToCenter::Heartbeat(current.advert.clone()))?;
                    }
                    last_report = Some(current);
                    continue;
                }
            }
            if let Some(message) = message {
                session.send(message)?;
                progress = true;
            }
        }
        if !progress {
            thread::sleep(POLL);
        }
    }
    drop(calls);
    let active = active();
    if !active && session.ws.ready() {
        let _ = session.send(ToCenter::Leave);
        let _ = session.flush();
    }
    session.ws.close();
    if active {
        link.stage.set("lease");
        Err(Fault::Timeout)
    } else {
        Err(Fault::Offline)
    }
}

pub(super) fn occupied_delay() -> Duration {
    jittered_delay(24_000)
}

fn backoff(level: u32) -> Duration {
    jittered_delay(1_000 << level.min(2))
}

fn jittered_delay(base: u64) -> Duration {
    let mut noise = [0; 4];
    let _ = websocket::random(&mut noise);
    let noise = u64::from(u32::from_be_bytes(noise));
    Duration::from_millis(base + noise % (base / 4 + 1))
}

#[allow(clippy::needless_pass_by_value)] // 拥有该连接线程的运行时、停止信号和状态引用。
pub(super) fn join(
    rt: Arc<Runtime>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<NodeStatus>>,
    (host, port): (&str, u16),
) {
    join_with(
        &rt,
        &stop,
        &status,
        (host, port),
        transport::tcp,
        super::login::current,
        thread::sleep,
    );
}

fn join_with<S: ConnStream>(
    rt: &Runtime,
    stop: &AtomicBool,
    status: &Mutex<NodeStatus>,
    (host, port): (&str, u16),
    connect: impl Fn(&str, u16, Duration, &dyn Fn() -> bool) -> Result<S, Fault>,
    login: impl Fn() -> String,
    sleep: impl Fn(Duration),
) {
    let span = jchtools_foundation::logging::operation_span("codeagent", "sharing_node_connection");
    let _entered = span.enter();
    let mut level = 0u32;
    let mut attempt = 0u64;
    let authority = format!("{host}:{port}");
    let active = || !stopped(stop, rt);
    while active() {
        if rt.node.intake.paused() {
            sleep(CHECK);
            continue;
        }
        attempt += 1;
        let link = Link::new("tcp");
        let generation = link.generation;
        let started = Instant::now();
        let connected = Cell::new(false);
        if attempt == 1 {
            *lock(status) = NodeStatus::Connecting;
        }
        tracing::info!(event = "sharing_node_connection_started", host, port, protocol = "ws", path = "/internal/nodes", attempt, %generation, handshake_timeout_secs = HANDSHAKE.as_secs(), "连接共享中心");
        let result = connect(host, port, HANDSHAKE, &|| !active()).and_then(|socket| {
            if !active() {
                return Err(Fault::Cancelled);
            }
            link.stage.set("websocket_upgrade");
            let ws = websocket::client(socket, &authority, &login(), true, &|| !active())?;
            link.stage.set("registration");
            node_session(
                (ws, &link),
                &|generation| rt.node.endpoint(generation),
                &|generation| rt.node.report(generation),
                &|catalog| rt.receive_catalog(catalog),
                &active,
                &|cooldown, catalog_online| {
                    connected.set(true);
                    *lock(status) = NodeStatus::Connected {
                        cooldown,
                        catalog_online,
                    };
                },
                (&rt.receipts, &rt.node.intake),
            )
        });
        let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
        if !active() {
            tracing::info!(event = "sharing_node_connection_stopped", host, port, attempt, %generation, stage = link.stage.get(), reason = "role_stopped", elapsed_ms, "本机共享已停止");
            break;
        }
        let (delay, reason) = match result {
            Ok(IpOccupied) => {
                *lock(status) = NodeStatus::Occupied;
                level = 0;
                (occupied_delay(), "ip_occupied")
            }
            Err(fault) => {
                let delay = backoff(if connected.get() { 0 } else { level });
                level = if connected.get() {
                    0
                } else {
                    level.saturating_add(1)
                };
                let reason = match fault {
                    Fault::Broken => "中心节点协议无效或不兼容",
                    fault => fault.message(),
                };
                *lock(status) = NodeStatus::Retrying(format!("连接中心断开：{reason}；正在等待重连"));
                (delay, connection_reason(fault))
            }
        };
        tracing::warn!(event = "sharing_node_reconnect_scheduled", host, port, attempt, %generation, stage = link.stage.get(), reason, ?result, elapsed_ms, retry_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX), "等待重新连接共享中心");
        let end = Instant::now() + delay;
        while active() && Instant::now() < end {
            sleep(CHECK.min(end.saturating_duration_since(Instant::now())));
        }
        if !active() {
            tracing::info!(event = "sharing_node_connection_stopped", host, port, attempt, %generation, stage = "retry_wait", reason = "role_stopped", "本机共享已停止");
        }
    }
    *lock(status) = NodeStatus::Disabled;
}
