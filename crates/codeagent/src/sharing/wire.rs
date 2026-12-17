//! 中心与共享节点的 WS 协议。网络线程只推进帧；模型执行和下游消费各自独立。

#[cfg(test)]
mod tests;
mod websocket;

use super::{transport, Advert, Endpoint, Event, Fault, Job, Runtime, Totals};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;
use websocket::{Packet, WebSocket, HANDSHAKE};

pub(super) const IP_OCCUPIED: &str = "当前 IP 已有共享节点在线，24～30 秒后自动重连";

#[derive(Debug, PartialEq)]
struct IpOccupied;

const LEASE: Duration = Duration::from_secs(30);
const HEARTBEAT: Duration = Duration::from_secs(10);
const CHECK: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(5);
const WINDOW: usize = 4;
const MAX_CALLS: usize = 64;
const MAX_RECEIPTS: usize = 4096;
const RECEIPT_TTL: Duration = Duration::from_secs(600);
const RECEIPT_RETRY: Duration = Duration::from_secs(1);

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
enum ToNode {
    Registered,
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
enum ToCenter {
    Register(Advert),
    Heartbeat(Advert),
    Leave,
    Reply {
        attempt: Uuid,
        event: Event,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway: Option<transport::ConnectFault>,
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

// 旧中心仍能识别 Offline，新中心从可选字段恢复具体原因。
impl ToCenter {
    fn reply(attempt: Uuid, mut event: Event) -> Self {
        let mut gateway = None;
        if let Event::Finished(_, Some(fault)) = &mut event {
            if let Fault::Gateway(detail) = *fault {
                gateway = Some(detail);
                *fault = Fault::Offline;
            }
        }
        Self::Reply {
            attempt,
            event,
            gateway,
        }
    }
}

struct Protocol {
    ws: WebSocket,
    ping: Option<Vec<u8>>,
}

impl Protocol {
    fn new(ws: WebSocket) -> Self {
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
        let deadline = Instant::now() + Duration::from_millis(job.remaining_ms.min(300_000));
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

    fn next_command(&self) -> Option<ToNode> {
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

    fn credit(state: &mut RemoteState) -> Option<ToNode> {
        let (&attempt, run) = state.runs.iter_mut().find(|(_, run)| run.credit > 0)?;
        let count = std::mem::take(&mut run.credit);
        run.used -= count;
        Some(ToNode::Credit { attempt, count })
    }

    fn dispatch(state: &mut RemoteState) -> Option<ToNode> {
        let attempt = state.pending.pop_front()?;
        let run = state.runs.get_mut(&attempt)?;
        let mut job = run.job.take()?;
        job.remaining_ms = u64::try_from(
            run.deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(0);
        tracing::info!(event = "sharing_dispatch_sent", %attempt, remaining_ms = job.remaining_ms, "分派节点任务");
        Some(ToNode::Dispatch(job))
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
            Ok(Event::Started) if !run.started => {
                run.started = true;
            }
            Ok(Event::Started) => return Ok(()),
            Ok(Event::Chunk(_) | Event::Usage(_) | Event::Refreshing) if !run.started => {
                return Err(Fault::Broken)
            }
            Err(_) if run.started => return Err(Fault::Broken),
            _ => (),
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
                if let Ok(event @ (Event::Started | Event::Usage(_))) = message {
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
pub(super) fn serve(
    rt: Arc<Runtime>,
    stop: Arc<AtomicBool>,
    stream: TcpStream,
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
    tracing::info!(event = "sharing_websocket_accepted", %ip, "收到共享节点连接");
    if let Ok(ws) = websocket::server(stream, headers) {
        let login = websocket::read_login(headers);
        let mut session = Protocol::new(ws);
        if let Err(fault) = center_session(&mut session, &rt.pool, &rt.ledger, ip, &login, &|| {
            stopped(&stop, &rt)
        }) {
            tracing::debug!(
                event = "codeagent_sharing_connection_closed",
                ?fault,
                "共享连接已断开"
            );
        }
        session.ws.close();
        tracing::info!(event = "sharing_websocket_closed", %ip, "共享节点连接关闭");
    } else {
        tracing::warn!(event = "sharing_websocket_handshake_failed", %ip, "共享节点握手失败");
    }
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

fn center_session(
    session: &mut Protocol,
    pool: &super::scheduler::Pool,
    ledger: &super::ledger::Ledger,
    ip: &str,
    login: &str,
    stop: &dyn Fn() -> bool,
) -> Result<(), Fault> {
    let ToCenter::Register(advert) = session.expect(stop)? else {
        return Err(Fault::Broken);
    };
    let id = advert.id;
    let generation = Uuid::new_v4();
    let endpoint = Arc::new(RemoteEndpoint::default());
    tracing::info!(event = "sharing_node_registration_requested", node_id = %id, %generation, %ip, %login, "收到节点注册");
    if !pool.register(generation, advert, ip, login, endpoint.clone()) {
        tracing::warn!(event = "sharing_node_registration_rejected", node_id = %id, %generation, %ip, reason = "ip_occupied", "节点注册被拒绝");
        session.send(ToNode::IpOccupied)?;
        let deadline = Instant::now() + HANDSHAKE;
        while !session.ws.ready() && !stop() && Instant::now() < deadline {
            if !session.flush()? {
                thread::sleep(POLL);
            }
        }
        return Ok(());
    }
    let _registration = Registration {
        pool,
        id,
        generation,
        endpoint: endpoint.clone(),
    };
    session.send(ToNode::Registered)?;
    tracing::info!(event = "sharing_node_registered", node_id = %id, %generation, %ip, "节点注册成功");
    let mut heartbeat = true;
    let mut cooldown = 0;
    let mut next_status = Instant::now();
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
                ToCenter::Heartbeat(advert) => {
                    if !pool.heartbeat(generation, advert) {
                        return Err(Fault::Offline);
                    }
                    heartbeat = true;
                }
                ToCenter::Reply {
                    attempt,
                    mut event,
                    gateway,
                } => {
                    if let (Event::Finished(_, Some(fault @ Fault::Offline)), Some(detail)) =
                        (&mut event, gateway)
                    {
                        *fault = Fault::Gateway(detail);
                    }
                    endpoint.reply(attempt, Ok(event))?;
                }
                ToCenter::Rejected { attempt, fault } => endpoint.reply(attempt, Err(fault))?,
                ToCenter::Leave => return Ok(()),
                ToCenter::LateUsage { attempt, totals } => {
                    if ledger.settle(attempt, id, totals).is_ok() {
                        acks.push_back(attempt);
                    }
                }
                ToCenter::Register(_) => return Err(Fault::Broken),
            }
        }
        if session.ws.ready() {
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
                session.send(message)?;
                progress = true;
            }
        }
        if !progress {
            thread::sleep(POLL);
        }
    }
    Err(Fault::Offline)
}

struct Receipt {
    attempt: Uuid,
    totals: Totals,
    created: Instant,
    sent: Option<(Uuid, Instant)>,
}

#[derive(Default)]
struct Receipts(Mutex<VecDeque<Receipt>>);

impl Receipts {
    fn save(&self, attempt: Uuid, totals: Totals) {
        let mut entries = lock(&self.0);
        if entries.iter().any(|receipt| receipt.attempt == attempt) {
            return;
        }
        if entries.len() == MAX_RECEIPTS {
            entries.pop_front();
        }
        entries.push_back(Receipt {
            attempt,
            totals,
            created: Instant::now(),
            sent: None,
        });
    }

    fn ack(&self, attempt: Uuid) {
        lock(&self.0).retain(|receipt| receipt.attempt != attempt);
    }

    fn next(&self, generation: Uuid, now: Instant) -> Option<ToCenter> {
        let mut entries = lock(&self.0);
        while entries
            .front()
            .is_some_and(|entry| now.saturating_duration_since(entry.created) >= RECEIPT_TTL)
        {
            entries.pop_front();
        }
        let receipt = entries.iter_mut().find(|receipt| {
            receipt.sent.is_none_or(|(sent_gen, sent_at)| {
                sent_gen != generation || now.saturating_duration_since(sent_at) >= RECEIPT_RETRY
            })
        })?;
        receipt.sent = Some((generation, now));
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
) -> Result<LocalRun, Fault> {
    let attempt = job.attempt;
    let deadline = Instant::now() + Duration::from_millis(job.remaining_ms.min(300_000));
    let (tx, rx) = mpsc::sync_channel(WINDOW);
    let stop = Arc::new(AtomicBool::new(false));
    let credit = Arc::new(AtomicUsize::new(WINDOW));
    let (worker_stop, worker_credit) = (Arc::clone(&stop), Arc::clone(&credit));
    let _worker = thread::Builder::new()
        .name("codeagent-shared-call".into())
        .spawn(move || {
            let cancelled = || worker_stop.load(Relaxed) || Instant::now() >= deadline;
            let mut started = false;
            let send =
                |reply| take_credit(&worker_credit, &cancelled) && tx.try_send(reply).is_ok();
            let result = endpoint.execute(
                job,
                &mut |event| {
                    match event {
                        Event::Started | Event::Refreshing => {
                            started |= matches!(event, Event::Started);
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
        message: ToNode,
        endpoint: &Arc<dyn Endpoint>,
        receipts: &Arc<Receipts>,
    ) -> Result<Option<ToCenter>, Fault> {
        match message {
            ToNode::Dispatch(job) => {
                let attempt = job.attempt;
                tracing::info!(event = "sharing_dispatch_received", %attempt, remaining_ms = job.remaining_ms, "收到节点任务");
                let run = if self.runs.len() >= MAX_CALLS {
                    Err(Fault::Busy)
                } else if job.remaining_ms == 0 {
                    Err(Fault::Deadline)
                } else {
                    launch(job, endpoint.clone(), Arc::clone(receipts))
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
            ToNode::Registered | ToNode::IpOccupied => return Err(Fault::Broken),
        }
        Ok(None)
    }

    fn reply(&mut self) -> Option<ToCenter> {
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

fn node_session(
    ws: WebSocket,
    endpoint: &dyn Fn(Uuid) -> Arc<dyn Endpoint>,
    advert: &dyn Fn(Uuid) -> Advert,
    active: &dyn Fn() -> bool,
    report: &dyn Fn(u64),
    receipts: &Arc<Receipts>,
) -> Result<IpOccupied, Fault> {
    // 代次只在各端本地使用：中心区分注册，节点区分执行许可和补报。
    let generation = Uuid::new_v4();
    let mut session = Protocol::new(ws);
    let mut last_advert = advert(generation);
    tracing::info!(event = "sharing_node_registration_sent", node_id = %last_advert.id, %generation, "发送节点注册");
    session.send(ToCenter::Register(last_advert.clone()))?;
    match session.expect(&|| !active())? {
        ToNode::Registered => {
            tracing::info!(event = "sharing_node_registration_accepted", node_id = %last_advert.id, %generation, "节点注册获接受")
        }
        ToNode::IpOccupied => {
            tracing::warn!(event = "sharing_node_registration_occupied", node_id = %last_advert.id, %generation, "节点地址已占用");
            return Ok(IpOccupied);
        }
        _ => return Err(Fault::Broken),
    }
    report(0);
    let endpoint = endpoint(generation);
    let mut calls = LocalCalls::default();
    let mut last_heartbeat = Instant::now();
    let mut last_renewal = last_heartbeat;
    let mut next_check = last_heartbeat + CHECK;
    let mut pending = None;
    let mut next_receipt = last_heartbeat;
    while active() && last_renewal.elapsed() < LEASE {
        let now = Instant::now();
        let mut progress = session.flush()?;
        if pending.is_none() {
            let (message, read) = session.recv()?;
            progress |= read;
            if let Some(message) = message {
                match message {
                    ToNode::Heartbeat => {
                        last_renewal = now;
                        report(0);
                    }
                    ToNode::Cooling(seconds) => {
                        last_renewal = now;
                        report(seconds);
                    }
                    _ => {}
                }
                pending = calls.receive(message, &endpoint, receipts)?;
            }
        }
        if session.ws.ready() {
            let mut message = pending.take();
            if message.is_none()
                && (now >= next_check || now.duration_since(last_heartbeat) >= HEARTBEAT)
            {
                let current = advert(generation);
                if now.duration_since(last_heartbeat) >= HEARTBEAT || current != last_advert {
                    last_advert = current;
                    message = Some(ToCenter::Heartbeat(last_advert.clone()));
                    last_heartbeat = now;
                }
                next_check = now + CHECK;
            }
            if message.is_none() && now >= next_receipt {
                message = receipts.next(generation, now);
                next_receipt = now + POLL;
            }
            if let Some(message) = message.or_else(|| calls.reply()) {
                // 在结束帧前发布额度或刷新变化，下一次分发不必等待定时心跳。
                if matches!(
                    message,
                    ToCenter::Reply {
                        event: Event::Finished(..),
                        ..
                    } | ToCenter::Rejected { .. }
                ) {
                    let current = advert(generation);
                    if current != last_advert {
                        last_advert = current;
                        last_heartbeat = now;
                        pending = Some(message);
                        session.send(ToCenter::Heartbeat(last_advert.clone()))?;
                        continue;
                    }
                }
                session.send(message)?;
                progress = true;
            }
        }
        if !progress {
            thread::sleep(POLL);
        }
    }
    drop(calls);
    if !active() && session.ws.ready() {
        let _ = session.send(ToCenter::Leave);
        let _ = session.flush();
    }
    session.ws.close();
    Err(Fault::Offline)
}

pub(super) fn occupied_delay() -> Duration {
    backoff(5)
}

fn backoff(level: u32) -> Duration {
    let base = (1_000u64 << level.min(5)).min(24_000);
    let mut noise = [0; 4];
    let _ = websocket::random(&mut noise);
    let noise = u64::from(u32::from_be_bytes(noise));
    Duration::from_millis(base + noise % (base / 4 + 1))
}

#[allow(clippy::needless_pass_by_value)] // 拥有该连接线程的运行时、停止信号和状态引用。
pub(super) fn join(
    rt: Arc<Runtime>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<String>>,
    (host, port): (&str, u16),
) {
    let mut level = 0u32;
    let receipts = Arc::new(Receipts::default());
    let authority = format!("{host}:{port}");
    let active = || !stopped(&stop, &rt);
    while active() {
        let connected = Cell::new(false);
        *lock(&status) = "正在连接中心…".into();
        let result = transport::tcp(host, port, HANDSHAKE, &|| !active()).and_then(|socket| {
            let ws = websocket::client(socket, &authority, &super::login::current())?;
            node_session(
                ws,
                &|generation| rt.node.endpoint(generation),
                &|generation| rt.node.advert(generation),
                &active,
                &|cooldown| {
                    connected.set(true);
                    *lock(&status) = if cooldown == 0 {
                        "已连接中心".into()
                    } else {
                        format!("冷却剩余 {cooldown} 秒")
                    };
                },
                &receipts,
            )
        });
        let delay = match result {
            Ok(IpOccupied) => {
                *lock(&status) = IP_OCCUPIED.into();
                level = 0;
                occupied_delay()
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
                *lock(&status) = format!("连接中心断开：{reason}；正在等待重连");
                delay
            }
        };
        let end = Instant::now() + delay;
        while active() && Instant::now() < end {
            thread::sleep(CHECK.min(end.saturating_duration_since(Instant::now())));
        }
    }
    *lock(&status) = "未共享".into();
}
