use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

use super::{day, ledger::Ledger, Advert, Endpoint, Event, Fault, Job, Metric, NodeRow, Sample};

const ROUTING_WINDOW: Duration = Duration::from_secs(60);
const RENT: Duration = Duration::from_secs(30);
const PHASE: Duration = Duration::from_secs(60);
const BUFFER_BYTES: usize = 32 * 1024 * 1024;
const BUFFER_CHUNKS: usize = 32 * 1024;

pub(super) struct Pool {
    ledger: Arc<Ledger>,
    state: Mutex<State>,
    clock: Arc<dyn Clock>,
}

trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn day(&self) -> i32;
}

struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn day(&self) -> i32 {
        day()
    }
}

#[derive(Default)]
struct State {
    nodes: BTreeMap<Uuid, Member>,
    routes: BTreeMap<String, ModelRoute>,
    stats: Counts,
}

#[derive(Default)]
struct ModelRoute {
    cursor: Option<Uuid>,
    recent: BTreeMap<Uuid, VecDeque<Instant>>,
}

#[derive(Default)]
struct Counts {
    requests: u64,
    dispatched: u64,
    started: u64,
    retries: u64,
    switches: u64,
    success: u64,
}

struct Member {
    advert: Advert,
    ip: String,
    login: String,
    last_seen: Instant,
    connection: Option<Connection>,
    cooldown: Option<Cooldown>,
    reason: Option<Fault>,
}

struct Connection {
    generation: Uuid,
    endpoint: Arc<dyn Endpoint>,
    active: u32,
    refreshing: u32,
    probe: bool,
}

struct Cooldown {
    until: Instant,
    strikes: u32,
    fault: Fault,
}

impl Member {
    fn online(&self, now: Instant) -> bool {
        self.connection.is_some() && now.saturating_duration_since(self.last_seen) < RENT
    }

    fn load(&self) -> u32 {
        self.advert
            .old_load
            .saturating_add(self.connection.as_ref().map_or(0, |c| c.active))
    }

    fn refreshing(&self) -> bool {
        self.advert.refreshing || self.connection.as_ref().is_some_and(|c| c.refreshing != 0)
    }

    fn selectable(&self, now: Instant) -> bool {
        self.online(now)
            && self.advert.ready
            && !self.advert.limited
            && !self.refreshing()
            && self.load() < self.advert.capacity
            && self.cooldown.as_ref().is_none_or(|c| c.until <= now)
            && self.connection.as_ref().is_some_and(|c| !c.probe)
    }

    fn supports(&self, model: &str) -> bool {
        self.advert
            .models
            .iter()
            .any(|candidate| candidate == model)
    }

    fn fail(&mut self, fault: Fault, now: Instant) {
        self.reason = Some(fault);
        if fault == Fault::Limited {
            self.advert.limited = true;
        }
        let quota = matches!(fault, Fault::Quota(_));
        if !(quota
            || matches!(
                fault,
                Fault::Auth
                    | Fault::RefreshFailed
                    | Fault::Timeout
                    | Fault::Broken
                    | Fault::Gateway(_)
                    | Fault::Offline
                    | Fault::NoCredential
            ))
        {
            return;
        }
        let strikes = if let Some(prior) = &self.cooldown {
            if prior.until > now && matches!(prior.fault, Fault::Quota(_)) && !quota {
                return;
            }
            if matches!(prior.fault, Fault::Quota(_)) == quota {
                prior.strikes.saturating_add(1)
            } else {
                0
            }
        } else {
            0
        };
        let default = if quota {
            300 * (1_u64 << strikes.min(4))
        } else {
            30 * (1_u64 << strikes.min(4))
        };
        let seconds = if let Fault::Quota(Some(seconds)) = fault {
            seconds.max(1)
        } else {
            default
        };
        let until = now
            .checked_add(Duration::from_secs(seconds))
            .unwrap_or(now + Duration::from_secs(default));
        self.cooldown = Some(Cooldown {
            until,
            strikes,
            fault,
        });
    }
}

struct Slot<'a> {
    pool: &'a Pool,
    id: Uuid,
    generation: Uuid,
    endpoint: Arc<dyn Endpoint>,
    probe: bool,
    refreshing: Cell<bool>,
}

impl Slot<'_> {
    fn state(&self, update: impl FnOnce(&mut Member)) {
        if let Some(node) = self.pool.lock().nodes.get_mut(&self.id) {
            if node
                .connection
                .as_ref()
                .is_some_and(|c| c.generation == self.generation)
            {
                update(node);
            }
        }
    }

    fn mark_refreshing(&self) {
        self.refreshing.set(true);
        self.state(|node| {
            if let Some(connection) = &mut node.connection {
                connection.refreshing += 1;
            }
        });
    }

    fn record(&self, result: Result<(), Fault>) {
        let now = self.pool.clock.now();
        self.state(|node| match result {
            Ok(()) => {
                if self.probe && node.cooldown.as_ref().is_some_and(|c| c.until <= now) {
                    node.cooldown = None;
                }
                if node.cooldown.is_none() && !node.advert.limited {
                    node.reason = None;
                }
            }
            Err(Fault::Cancelled | Fault::Deadline) => (),
            Err(fault) => node.fail(fault, now),
        });
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.state(|node| {
            if let Some(connection) = &mut node.connection {
                connection.active -= 1;
                connection.refreshing -= u32::from(self.refreshing.get());
                if self.probe {
                    connection.probe = false;
                }
            }
        });
    }
}

impl Pool {
    pub(super) fn new(ledger: Arc<Ledger>) -> Self {
        Self::with_clock(ledger, Arc::new(SystemClock))
    }

    fn with_clock(ledger: Arc<Ledger>, clock: Arc<dyn Clock>) -> Self {
        Self {
            ledger,
            state: Mutex::default(),
            clock,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn register(
        &self,
        generation: Uuid,
        advert: Advert,
        ip: &str,
        login: &str,
        endpoint: Arc<dyn Endpoint>,
    ) -> bool {
        let mut state = self.lock();
        let now = self.clock.now();
        if state
            .nodes
            .get(&advert.id)
            .and_then(|node| node.connection.as_ref())
            .is_some_and(|c| c.generation == generation)
        {
            return true;
        }
        // CS-02：先判定地址归属，再迁移 UUID 或更新账本。忙碌、冷却仍算在线。
        if let Some((&id, owner)) = state.nodes.iter().find(|(_, node)| node.ip == ip) {
            if owner.online(now) {
                return false;
            }
            if id != advert.id {
                state.nodes.remove(&id);
            }
        }
        if let Some(node) = state.nodes.get_mut(&advert.id) {
            if node
                .cooldown
                .as_ref()
                .is_some_and(|c| c.fault == Fault::Offline)
            {
                node.cooldown = None;
                node.reason = None;
            }
            node.last_seen = now;
            ip.clone_into(&mut node.ip);
            login.clone_into(&mut node.login);
            node.connection = Some(Connection {
                generation,
                endpoint,
                active: 0,
                refreshing: 0,
                probe: false,
            });
            node.advert = advert;
            Self::persist(&self.ledger.register(node.advert.id, ip, login));
        } else {
            Self::persist(&self.ledger.register(advert.id, ip, login));
            state.nodes.insert(
                advert.id,
                Member {
                    advert,
                    ip: ip.to_owned(),
                    login: login.to_owned(),
                    last_seen: now,
                    connection: Some(Connection {
                        generation,
                        endpoint,
                        active: 0,
                        refreshing: 0,
                        probe: false,
                    }),
                    cooldown: None,
                    reason: None,
                },
            );
        }
        true
    }

    pub(super) fn heartbeat(&self, generation: Uuid, advert: Advert) -> bool {
        let mut state = self.lock();
        let now = self.clock.now();
        let Some(node) = state.nodes.get_mut(&advert.id) else {
            return false;
        };
        if !node.online(now)
            || node
                .connection
                .as_ref()
                .is_none_or(|c| c.generation != generation)
        {
            return false;
        }
        if node.advert.limited && !advert.limited && node.reason == Some(Fault::Limited) {
            node.reason = None;
        }
        node.advert = advert;
        node.last_seen = now;
        true
    }

    pub(super) fn current(&self, id: Uuid, generation: Uuid) -> bool {
        let state = self.lock();
        let now = self.clock.now();
        state.nodes.get(&id).is_some_and(|node| {
            node.online(now)
                && node
                    .connection
                    .as_ref()
                    .is_some_and(|c| c.generation == generation)
        })
    }

    pub(super) fn disconnect(&self, id: Uuid, generation: Uuid) {
        let mut state = self.lock();
        if let Some(node) = state.nodes.get_mut(&id) {
            if node
                .connection
                .as_ref()
                .is_some_and(|c| c.generation == generation)
            {
                node.connection = None;
            }
        }
    }

    pub(super) fn available(&self, model: &str) -> usize {
        let state = self.lock();
        let now = self.clock.now();
        state
            .nodes
            .values()
            .filter(|node| node.supports(model) && node.selectable(now))
            .count()
    }

    pub(super) fn cooldown(&self, id: Uuid) -> u64 {
        self.lock()
            .nodes
            .get(&id)
            .and_then(|node| node.cooldown.as_ref())
            .map_or(0, |c| seconds_left(c.until, self.clock.now()))
    }

    pub(super) fn rows(&self) -> (String, Vec<NodeRow>) {
        let (summary, mut rows) = self.live_rows();
        let Ok(mut metrics) = self.ledger.metrics(self.clock.day()) else {
            tracing::warn!(
                event = "codeagent_sharing_metrics_failed",
                "共享性能统计不可用"
            );
            return (
                format!("{summary}；性能统计暂不可用"),
                rows.into_iter().map(|(_, row)| row).collect(),
            );
        };
        for (id, row) in &mut rows {
            if let Some(values) = metrics.remove(id) {
                row.metrics = values;
            }
        }
        (summary, rows.into_iter().map(|(_, row)| row).collect())
    }

    fn live_rows(&self) -> (String, Vec<(Uuid, NodeRow)>) {
        let state = self.lock();
        let now = self.clock.now();
        let mut online = 0_usize;
        let mut available = 0_usize;
        let rows = state
            .nodes
            .iter()
            .map(|(&id, node)| {
                let connected = node.online(now);
                let selectable = node.selectable(now);
                let active = if connected { node.load() } else { 0 };
                online += usize::from(connected);
                available += usize::from(selectable);
                let cooldown = node
                    .cooldown
                    .as_ref()
                    .map_or(0, |c| seconds_left(c.until, now));
                let last = now.saturating_duration_since(node.last_seen).as_secs();
                let status = if !connected {
                    "离线"
                } else if node.advert.limited {
                    "今日已达限"
                } else if node.refreshing() {
                    "刷新中"
                } else if cooldown > 0 {
                    "冷却中"
                } else if node.connection.as_ref().is_some_and(|c| c.probe) {
                    "恢复试探中"
                } else if !node.advert.ready {
                    "未就绪"
                } else if active >= node.advert.capacity {
                    "已满载"
                } else {
                    "就绪"
                };
                let reason = if !connected && node.connection.is_some() {
                    "心跳已过期"
                } else if !connected {
                    "节点连接已断开"
                } else if node.advert.limited {
                    Fault::Limited.message()
                } else if cooldown > 0 {
                    node.cooldown.as_ref().map_or("", |c| c.fault.message())
                } else if let Some(fault) = node.reason {
                    fault.message()
                } else if !node.advert.ready {
                    "节点未报告就绪"
                } else {
                    ""
                };
                let row = NodeRow {
                    id: id.to_string(),
                    ip: node.ip.clone(),
                    login: node.login.clone(),
                    state: status.to_owned(),
                    online: connected,
                    ready: selectable,
                    active,
                    capacity: node.advert.capacity,
                    load: if connected {
                        format!("{active}/{}", node.advert.capacity)
                    } else {
                        "—（过期）".to_owned()
                    },
                    heartbeat: format!("{last} 秒前"),
                    reason: reason.to_owned(),
                    cooldown,
                    metrics: std::array::from_fn(|_| Metric {
                        success: "—".to_owned(),
                        first: "—".to_owned(),
                        speed: "—".to_owned(),
                    }),
                };
                (id, row)
            })
            .collect();
        let Counts {
            requests,
            dispatched,
            started,
            retries,
            switches,
            success,
        } = &state.stats;
        (format!("在线 {online}｜可用 {available}｜请求 {requests}｜分发 {dispatched}｜上游尝试 {started}｜原机重试 {retries}｜换机 {switches}｜成功 {success}"), rows)
    }

    fn persist(result: &Result<(), String>) {
        if result.is_err() {
            tracing::warn!(
                event = "codeagent_sharing_ledger_write_failed",
                "共享用量记录失败，统计可能不完整"
            );
        }
    }

    fn reserve(
        &self,
        candidates: &BTreeSet<Uuid>,
        model: &str,
        switched: bool,
    ) -> Result<Slot<'_>, Fault> {
        let mut state = self.lock();
        let now = self.clock.now();
        if candidates.is_empty() {
            return Err(no_candidate(&state, model, now));
        }
        let State { nodes, routes, .. } = &mut *state;
        // 记录跟随模型和机器，重连不清零。窗口过期不影响在途占位。
        let route = routes.entry(model.to_owned()).or_default();
        route.recent.retain(|_, times| {
            while times
                .front()
                .is_some_and(|&t| now.duration_since(t) >= ROUTING_WINDOW)
            {
                times.pop_front();
            }
            !times.is_empty()
        });
        let Some(node) = nodes
            .values_mut()
            .filter(|node| {
                candidates.contains(&node.advert.id) && node.supports(model) && node.selectable(now)
            })
            .min_by_key(|node| {
                let id = node.advert.id;
                let count = route.recent.get(&id).map_or(0, VecDeque::len);
                (count, route.cursor.is_some_and(|cursor| id <= cursor), id)
            })
        else {
            return Err(no_candidate(&state, model, now));
        };
        let id = node.advert.id;
        let probe = node.cooldown.is_some();
        let connection = node.connection.as_mut().ok_or(Fault::Offline)?;
        connection.active += 1;
        connection.probe = probe;
        let slot = Slot {
            pool: self,
            id,
            generation: connection.generation,
            endpoint: Arc::clone(&connection.endpoint),
            probe,
            refreshing: Cell::new(false),
        };
        route.recent.entry(id).or_default().push_back(now);
        route.cursor = Some(id);
        state.stats.dispatched += 1;
        state.stats.switches += u64::from(switched);
        Ok(slot)
    }

    pub(super) fn dispatch(
        &self,
        employee: &str,
        request: Uuid,
        body: &Value,
        deadline: Instant,
        emit: &mut dyn FnMut(Value) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault> {
        let input = Input {
            employee,
            request,
            body,
            deadline,
            cancel,
        };
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .ok_or(Fault::Invalid)?;
        let mut candidates: BTreeSet<_> = {
            let mut state = self.lock();
            let now = self.clock.now();
            state.stats.requests += 1;
            state
                .nodes
                .iter()
                .filter(|(_, node)| node.supports(model) && node.selectable(now))
                .map(|(&id, _)| id)
                .collect()
        };
        let mut last_failure = None;
        loop {
            input.check(self.clock.now())?;
            let slot = self
                .reserve(&candidates, model, last_failure.is_some())
                .map_err(|reason| {
                    // 保留本次请求中已经确认的网关故障。全员达限等更具体的调度结论仍优先。
                    let fault = match (reason, last_failure) {
                        (
                            Fault::Busy,
                            Some(
                                fault @ (Fault::Gateway(_)
                                | Fault::Auth
                                | Fault::NoCredential
                                | Fault::RefreshFailed
                                | Fault::Timeout),
                            ),
                        ) => fault,
                        _ => reason,
                    };
                    tracing::warn!(
                        component = "codeagent",
                        event = "codeagent_dispatch_exhausted",
                        request_id = %request,
                        ?fault,
                        attempted = last_failure.is_some(),
                        "无可用共享节点"
                    );
                    fault
                })?;
            candidates.remove(&slot.id);
            let mut output = Output::new(body, emit);
            let mut result = self.attempt(&slot, &input, false, &mut output);
            if result == Err(Fault::Auth) && !output.committed {
                input.check(self.clock.now())?;
                if self.current(slot.id, slot.generation) {
                    let mut state = self.lock();
                    state.stats.dispatched += 1;
                    state.stats.retries += 1;
                    drop(state);
                    output.reset();
                    result = self.attempt(&slot, &input, true, &mut output);
                } else {
                    result = Err(Fault::Offline);
                }
            }
            slot.record(result);
            drop(slot);
            match result {
                Ok(()) => {
                    output.flush(&input, self.clock.as_ref())?;
                    self.lock().stats.success += 1;
                    return Ok(());
                }
                Err(fault) if output.committed || !can_switch(fault) => return Err(fault),
                Err(Fault::Busy) if last_failure.is_some() => (),
                Err(fault) => last_failure = Some(fault),
            }
        }
    }

    fn attempt(
        &self,
        slot: &Slot<'_>,
        input: &Input<'_>,
        retry: bool,
        output: &mut Output<'_>,
    ) -> Result<(), Fault> {
        let now = self.clock.now();
        input.check(now)?;
        if !self.current(slot.id, slot.generation) {
            return Err(Fault::Offline);
        }
        let id = Uuid::new_v4();
        let day = self.clock.day();
        let job = Job {
            request: input.request,
            attempt: id,
            day,
            body: input.body.clone(),
            retry,
            remaining_ms: u64::try_from(input.deadline.duration_since(now).as_millis())
                .unwrap_or(u64::MAX)
                .max(1),
        };
        let phase = Cell::new(now + PHASE);
        let stopped = Cell::new(None);
        let rejected = Cell::new(None);
        let mut started = false;
        let mut refreshing = false;
        let mut finished = None;
        let active = || {
            if let Some(fault) = rejected.get().or(stopped.get()) {
                return Err(fault);
            }
            let now = self.clock.now();
            input.check(now)?;
            if !self.current(slot.id, slot.generation) {
                return Err(Fault::Offline);
            }
            if now >= phase.get() {
                return Err(Fault::Timeout);
            }
            Ok(now)
        };
        let cancelled = || {
            active().is_err_and(|fault| {
                stopped.set(Some(fault));
                true
            })
        };
        let transport = slot.endpoint.execute(
            job,
            &mut |event| {
                match event {
                    Event::Started if !started && finished.is_none() => {
                        if let Err(fault) = active() {
                            stopped.set(Some(fault));
                        }
                        started = true;
                        Self::persist(&self.ledger.begin(id, slot.id, input.employee, day));
                        self.lock().stats.started += 1;
                        phase.set(self.clock.now() + PHASE);
                    }
                    Event::Usage(tokens) if started => {
                        if !refreshing && finished.is_none() {
                            if let Ok(now) = active() {
                                phase.set(now + PHASE);
                            }
                        }
                        Self::persist(&self.ledger.settle(id, slot.id, tokens));
                    }
                    Event::Finished(sample, fault) if finished.is_none() => {
                        if let Err(reason) = active() {
                            stopped.set(Some(reason));
                        }
                        finished = Some((sample, fault));
                    }
                    Event::Refreshing if started && !refreshing && finished.is_none() => {
                        if let Ok(now) = active() {
                            if retry || output.committed {
                                rejected.set(Some(Fault::Auth));
                            } else {
                                refreshing = true;
                                slot.mark_refreshing();
                                phase.set(now + PHASE);
                            }
                        } else {
                            let _ = cancelled();
                        }
                    }
                    Event::Chunk(chunk) if started && !refreshing && finished.is_none() => {
                        match active() {
                            Ok(now) => {
                                phase.set(now + PHASE);
                                if let Err(fault) = output.push(chunk) {
                                    rejected.set(Some(fault));
                                }
                            }
                            Err(fault) => stopped.set(Some(fault)),
                        }
                    }
                    _ => (),
                }
                if finished.is_some() {
                    stopped.get().is_none() && rejected.get().is_none()
                } else {
                    !cancelled()
                }
            },
            &cancelled,
        );
        // 结束后返回前不再用阶段计时裁决，以事件抵达的时刻为准。
        let fault = input
            .check(self.clock.now())
            .err()
            .or(rejected.get())
            .or(stopped.get())
            .or_else(|| {
                if finished.is_none() {
                    active().err()
                } else {
                    None
                }
            });
        let result = fault.map_or_else(
            || match (finished, transport) {
                (Some((_, Some(Fault::Auth))), _) if !retry && !refreshing => {
                    Err(if output.committed {
                        Fault::Auth
                    } else {
                        Fault::RefreshFailed
                    })
                }
                (Some((_, Some(fault))), _) => Err(fault),
                (Some((_, None)), _) if started => Ok(()),
                (_, Err(fault)) => Err(if fault == Fault::Auth {
                    Fault::RefreshFailed
                } else {
                    fault
                }),
                _ => Err(Fault::Broken),
            },
            Err,
        );
        if started {
            let mut sample = finished.map_or(
                Sample {
                    success: false,
                    cancelled: true,
                    first_ms: None,
                    generation_ms: 0,
                },
                |(sample, _)| sample,
            );
            if fault == Some(Fault::Cancelled) || result == Err(Fault::Cancelled) {
                sample.cancelled = true;
            }
            Self::persist(&self.ledger.finish(id, slot.id, sample));
        }
        if let Err(fault) = result {
            tracing::warn!(
                component = "codeagent",
                event = "codeagent_sharing_attempt_failed",
                request_id = %input.request,
                attempt = %id,
                node = %slot.id,
                retry,
                started,
                committed = output.committed,
                elapsed_ms = %self.clock.now().saturating_duration_since(now).as_millis(),
                ?fault,
                "共享尝试失败"
            );
        }
        result
    }
}

struct Input<'a> {
    employee: &'a str,
    request: Uuid,
    body: &'a Value,
    deadline: Instant,
    cancel: &'a dyn Fn() -> bool,
}

impl Input<'_> {
    fn check(&self, now: Instant) -> Result<(), Fault> {
        if now >= self.deadline {
            Err(Fault::Deadline)
        } else if (self.cancel)() {
            Err(Fault::Cancelled)
        } else {
            Ok(())
        }
    }
}

struct Output<'a> {
    stream: bool,
    include_usage: bool,
    committed: bool,
    chunks: Vec<Value>,
    bytes: usize,
    emit: &'a mut dyn FnMut(Value) -> bool,
}

impl<'a> Output<'a> {
    fn new(body: &Value, emit: &'a mut dyn FnMut(Value) -> bool) -> Self {
        Self {
            stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
            include_usage: body
                .pointer("/stream_options/include_usage")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            committed: false,
            chunks: Vec::new(),
            bytes: 0,
            emit,
        }
    }

    fn push(&mut self, chunk: Value) -> Result<(), Fault> {
        if self.stream {
            let choices = chunk
                .get("choices")
                .and_then(Value::as_array)
                .ok_or(Fault::Broken)?;
            if choices.is_empty()
                && (!self.include_usage || chunk.get("usage").is_none_or(Value::is_null))
            {
                return Ok(());
            }
            // 回调可能已写入响应头，即使随后发送正文失败也不可换机。
            self.committed = true;
            return if (self.emit)(chunk) {
                Ok(())
            } else {
                Err(Fault::Cancelled)
            };
        }
        if self.chunks.len() >= BUFFER_CHUNKS {
            return Err(Fault::Broken);
        }
        let mut budget = Budget(BUFFER_BYTES - self.bytes);
        serde_json::to_writer(&mut budget, &chunk).map_err(|_| Fault::Broken)?;
        self.bytes = BUFFER_BYTES - budget.0;
        self.chunks.push(chunk);
        Ok(())
    }

    fn reset(&mut self) {
        self.chunks.clear();
        self.bytes = 0;
    }

    fn flush(&mut self, input: &Input<'_>, clock: &dyn Clock) -> Result<(), Fault> {
        for chunk in self.chunks.drain(..) {
            input.check(clock.now())?;
            if !(self.emit)(chunk) {
                return Err(Fault::Cancelled);
            }
        }
        input.check(clock.now())
    }
}

struct Budget(usize);
impl std::io::Write for Budget {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(data.len())
            .ok_or(std::io::ErrorKind::OutOfMemory)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn seconds_left(until: Instant, now: Instant) -> u64 {
    let left = until.saturating_duration_since(now);
    left.as_secs() + u64::from(left.subsec_nanos() != 0)
}

fn no_candidate(state: &State, model: &str, now: Instant) -> Fault {
    // 冷却期没有新尝试。仅当唯一匹配节点确实因上次故障冷却时才返回该原因。
    let mut matching = state.nodes.values().filter(|node| node.supports(model));
    if let (Some(node), None) = (matching.next(), matching.next()) {
        if node.online(now)
            && node.advert.ready
            && !node.advert.limited
            && !node.refreshing()
            && node.load() < node.advert.capacity
        {
            if let Some(c) = node
                .cooldown
                .as_ref()
                .filter(|c| c.until > now && !matches!(c.fault, Fault::Quota(_)))
            {
                return c.fault;
            }
        }
    }
    let mut matches = false;
    let mut wait = None;
    for node in state.nodes.values().filter(|node| node.supports(model)) {
        // 未就绪、失联和满载都是独立的故障，不能据其他节点的额度伪造等待提示。
        if !node.online(now)
            || !node.advert.ready
            || node.refreshing()
            || node.load() >= node.advert.capacity
        {
            return Fault::Busy;
        }
        matches = true;
        let quota = node
            .cooldown
            .as_ref()
            .filter(|c| matches!(c.fault, Fault::Quota(_)) && c.until > now);
        if !node.advert.limited {
            let Some(quota) = quota else {
                return Fault::Busy;
            };
            let seconds = seconds_left(quota.until, now);
            wait = Some(wait.map_or(seconds, |old: u64| old.min(seconds)));
        }
    }
    if matches {
        Fault::Quota(wait)
    } else {
        Fault::Busy
    }
}

fn can_switch(fault: Fault) -> bool {
    matches!(
        fault,
        Fault::Auth
            | Fault::Quota(_)
            | Fault::Busy
            | Fault::Limited
            | Fault::Gateway(_)
            | Fault::Offline
            | Fault::Timeout
            | Fault::Broken
            | Fault::NoCredential
            | Fault::RefreshFailed
    )
}

#[cfg(test)]
mod tests;
