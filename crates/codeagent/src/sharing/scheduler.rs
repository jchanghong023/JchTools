use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

use super::{
    day, ledger::Ledger, Advert, Catalog, Endpoint, Event, Fault, Job, Metric, NodeRow, Report,
    Sample,
};

mod recovery;

const ROUTING_WINDOW: Duration = Duration::from_secs(60);
const RENT: Duration = Duration::from_secs(30);
const ACCOUNTING_BACKOFF: Duration = Duration::from_secs(5);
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
    catalog: HashMap<String, Uuid>,
    nodes: BTreeMap<Uuid, Member>,
    displaced: HashMap<Uuid, Health>,
    routes: BTreeMap<String, ModelRoute>,
    stats: Counts,
    accelerated: bool,
}

#[derive(Default)]
struct ModelRoute {
    version: Uuid,
    active: usize,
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
    eligible: HashMap<String, Grant>,
    ip: String,
    login: String,
    last_seen: Instant,
    registration_retry: Option<Instant>,
    connection: Option<Connection>,
    health: Health,
}

#[derive(Default)]
struct Health {
    recovery: Option<Cooldown>,
    probe_timeouts: u32,
    quota: Option<Quota>,
    retry_until: Option<Instant>,
    round: u64,
    reason: Option<Fault>,
}

struct Connection {
    generation: Uuid,
    endpoint: Arc<dyn Endpoint>,
    active: u32,
    refreshing: u32,
    probe: bool,
    legacy: bool,
    revision: Option<u64>,
    rejected: HashMap<String, Grant>,
}

impl Connection {
    fn new(generation: Uuid, endpoint: Arc<dyn Endpoint>) -> Self {
        Self {
            generation,
            endpoint,
            active: 0,
            refreshing: 0,
            probe: false,
            legacy: false,
            revision: None,
            rejected: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Grant {
    version: Uuid,
    proof: u64,
}

struct Cooldown {
    model: String,
    until: Instant,
    strikes: u32,
    fault: Fault,
}

struct Quota {
    until: Instant,
    strikes: u32,
}

impl Health {
    fn protected(&self, now: Instant) -> bool {
        self.quota.as_ref().is_some_and(|quota| quota.until > now)
            || self.retry_until.is_some_and(|until| until > now)
    }

    fn defer_retry(&mut self, until: Instant) {
        self.retry_until = Some(self.retry_until.map_or(until, |prior| prior.max(until)));
    }

    fn quota_wait(&self, now: Instant) -> Option<u64> {
        self.quota
            .as_ref()
            .filter(|quota| quota.until > now)
            .map(|quota| seconds_left(quota.until, now))
    }

    fn left(&self, now: Instant) -> u64 {
        self.recovery
            .iter()
            .map(|recovery| recovery.until)
            .chain(self.quota.iter().map(|quota| quota.until))
            .chain(self.retry_until)
            .max()
            .map_or(0, |until| seconds_left(until, now))
    }

    fn keep_on_move(&self, now: Instant) -> bool {
        self.recovery
            .as_ref()
            .is_some_and(|c| c.fault != Fault::Offline)
            || self.protected(now)
    }

    fn reconnect(&mut self) {
        if self
            .recovery
            .as_ref()
            .is_some_and(|c| c.fault == Fault::Offline)
        {
            self.recovery = None;
            if self.reason == Some(Fault::Offline) {
                self.reason = None;
            }
        }
    }

    fn clear_expired_protection(&mut self, now: Instant) {
        if self.quota.as_ref().is_some_and(|quota| quota.until <= now) {
            self.quota = None;
        }
        if self.retry_until.is_some_and(|until| until <= now) {
            self.retry_until = None;
        }
    }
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

    fn ready(&self, now: Instant) -> bool {
        self.online(now)
            && self.registration_retry.is_none()
            && self.advert.ready
            && !self.advert.limited
            && !self.refreshing()
            && self.load() < self.advert.capacity
            && self.connection.as_ref().is_some_and(|c| !c.probe)
    }

    fn selectable(&self, now: Instant) -> bool {
        self.ready(now) && self.health.recovery.is_none() && !self.health.protected(now)
    }

    fn grant(&self, model: &str) -> Option<Grant> {
        self.eligible.get(model).copied()
    }

    fn update_advert(&mut self, mut advert: Advert, now: Instant, pool: &Pool) {
        if self.registration_retry.is_some_and(|until| until <= now) {
            self.registration_retry = pool.register_usage(advert.id, &self.ip, &self.login);
        }
        if self.advert.limited && !advert.limited && self.health.reason == Some(Fault::Limited) {
            self.health.reason = self.health.recovery.as_ref().map(|c| c.fault);
        }
        advert.models = Vec::new();
        self.advert = advert;
        self.last_seen = now;
    }

    fn fail(&mut self, fault: Fault, now: Instant, model: &str) {
        match fault {
            Fault::Limited => self.limit(),
            Fault::Quota(wait) => self.quota(wait, now, model),
            Fault::Auth
            | Fault::RefreshFailed
            | Fault::Timeout
            | Fault::Broken
            | Fault::Gateway(_)
            | Fault::Offline
            | Fault::NoCredential => self.cool(fault, now, model),
            _ => self.health.reason = Some(fault),
        }
    }

    fn limit(&mut self) {
        self.advert.limited = true;
        self.health.reason = Some(Fault::Limited);
    }

    fn quota(&mut self, wait: Option<u64>, now: Instant, model: &str) {
        let prior = self.health.quota.as_ref();
        // 同轮在途回复可以延长保护，但不能缩短等待或额外提高下一轮退避。
        let strikes = prior.map_or(0, |quota| {
            quota.strikes.saturating_add(u32::from(quota.until <= now))
        });
        let default = 300 * (1_u64 << strikes.min(4));
        let proposed = wait_until(now, wait.unwrap_or(default).max(1), default);
        let until = prior.map_or(proposed, |quota| quota.until.max(proposed));
        let seconds = seconds_left(until, now);
        self.health.quota = Some(Quota { until, strikes });
        self.health.reason = Some(Fault::Quota(Some(seconds)));
        tracing::warn!(event = "codeagent_quota_cooldown", node = %self.advert.id,
            model, round = self.health.round, strikes, seconds, "节点额度冷却");
    }

    fn cool(&mut self, fault: Fault, now: Instant, model: &str) {
        let strikes = self
            .health
            .recovery
            .as_ref()
            .map_or(0, |c| c.strikes.saturating_add(1));
        let default = [5, 10, 20, 30, 60][strikes.min(4) as usize];
        let seconds = match fault {
            Fault::Rate(Some(seconds)) => seconds.max(default),
            _ => default,
        };
        self.health.reason = Some(fault);
        let until = wait_until(now, seconds, default);
        self.health.round += 1;
        tracing::warn!(event = "codeagent_cooldown_started", node = %self.advert.id,
            model, ?fault, round = self.health.round, strikes, seconds, "节点进入冷却");
        self.health.recovery = Some(Cooldown {
            model: model.to_owned(),
            until,
            strikes,
            fault,
        });
    }
}

struct Slot<'a> {
    pool: &'a Pool,
    model: &'a str,
    grant: Grant,
    id: Uuid,
    generation: Uuid,
    endpoint: Arc<dyn Endpoint>,
    probe: bool,
    recovery: bool,
    round: u64,
    refreshing: Cell<bool>,
}

impl Slot<'_> {
    fn member<'a>(&self, state: &'a mut State) -> Option<&'a mut Member> {
        state.nodes.get_mut(&self.id).filter(|node| {
            node.connection
                .as_ref()
                .is_some_and(|connection| connection.generation == self.generation)
        })
    }

    fn start_attempt(&self, retry: bool, now: Instant) -> Result<(), Fault> {
        let mut state = self.pool.lock();
        let node = state
            .nodes
            .get(&self.id)
            .filter(|node| node.online(now))
            .ok_or(Fault::Offline)?;
        let connection = node
            .connection
            .as_ref()
            .filter(|c| c.generation == self.generation)
            .ok_or(Fault::Offline)?;
        let version = state.catalog.get(self.model);
        if retry {
            // 同账号续跑允许刷新或删除导致资格不再发布，但明确拒绝或同名换代会使续跑失效。
            if state
                .routes
                .get(self.model)
                .is_none_or(|route| route.version != self.grant.version)
            {
                return Err(if version.is_some() {
                    Fault::Busy
                } else {
                    Fault::UnknownModel
                });
            }
            if connection
                .rejected
                .get(self.model)
                .is_some_and(|rejected| rejected.proof >= self.grant.proof)
            {
                return Err(Fault::Busy);
            }
            if !self.recovery {
                state.stats.dispatched += 1;
                state.stats.retries += 1;
            }
        } else if *version.ok_or(Fault::UnknownModel)? != self.grant.version
            || node.grant(self.model) != Some(self.grant)
        {
            return Err(Fault::Busy);
        }
        Ok(())
    }

    fn reject(&self, fault: Fault) {
        let mut state = self.pool.lock();
        if state
            .routes
            .get(self.model)
            .is_none_or(|route| route.version != self.grant.version)
        {
            return;
        }
        let Some(node) = self.member(&mut state) else {
            return;
        };
        let Some(connection) = node.connection.as_mut() else {
            return;
        };
        // 其他模型的变化可能提高快照版本，但不能替代本模型的成功复验。
        if let Some(rejected) = connection.rejected.get_mut(self.model) {
            rejected.proof = rejected.proof.max(self.grant.proof);
        } else {
            connection
                .rejected
                .insert(self.model.to_owned(), self.grant);
        }
        if node
            .eligible
            .get(self.model)
            .is_none_or(|grant| grant.proof <= self.grant.proof)
        {
            node.eligible.remove(self.model);
            node.health.reason = Some(fault);
        }
    }

    fn mark_refreshing(&self) {
        self.refreshing.set(true);
        if let Some(connection) = self
            .member(&mut self.pool.lock())
            .and_then(|node| node.connection.as_mut())
        {
            connection.refreshing += 1;
        }
    }

    fn protect_retry_after(&self, seconds: u64, now: Instant) {
        let mut state = self.pool.lock();
        let Some(node) = self.member(&mut state) else {
            return;
        };
        let until = wait_until(now, seconds, 60);
        node.health.defer_retry(until);
        tracing::info!(event = "codeagent_recovery_retry_after", node = %self.id, model = self.model,
            round = node.health.round, wait_seconds = node.health.left(now), "保留上游指定等待");
    }

    fn record(&self, result: Result<(), Fault>) {
        let now = self.pool.clock.now();
        let mut state = self.pool.lock();
        let Some(node) = self.member(&mut state) else {
            return;
        };
        if node.health.round != self.round
            && !matches!(result, Err(Fault::Quota(_) | Fault::Limited))
        {
            return;
        }
        match result {
            Ok(()) => {
                if self.probe {
                    node.health.clear_expired_protection(now);
                }
                if node.health.recovery.is_none()
                    && !node.health.protected(now)
                    && !node.advert.limited
                {
                    node.health.reason = None;
                }
            }
            Err(Fault::Cancelled | Fault::Deadline | Fault::Forbidden | Fault::UnknownModel
                | Fault::TooLarge(_)) => (),
            Err(fault) => node.fail(fault, now, self.model),
        }
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut state = self.pool.lock();
        let accelerated = state.accelerated;
        if let Some(node) = self.member(&mut state) {
            if let Some(connection) = node.connection.as_mut() {
                connection.active -= 1;
                connection.refreshing -= u32::from(self.refreshing.get());
                if self.probe {
                    connection.probe = false;
                }
            }
            if accelerated && !node.eligible.is_empty() && node.selectable(self.pool.clock.now()) {
                state.accelerated = false;
            }
        }
        if let Some(route) = state.routes.get_mut(self.model) {
            route.active -= 1;
            if route.active == 0 && !state.catalog.contains_key(self.model) {
                state.routes.remove(self.model);
            }
        }
    }
}

impl Pool {
    pub(super) fn new(ledger: Arc<Ledger>) -> Arc<Self> {
        Arc::new(Self::with_clock(ledger, Arc::new(SystemClock)))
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

    pub(super) fn set_catalog(&self, catalog: &Catalog) {
        let mut state = self.lock();
        let State {
            catalog: previous,
            nodes,
            routes,
            ..
        } = &mut *state;
        if *previous == catalog.versions {
            return;
        }
        routes.retain(|model, route| {
            let version = catalog.versions.get(model);
            if version != previous.get(model) {
                if let Some(&version) = version {
                    route.version = version;
                }
                route.cursor = None;
                route.recent.clear();
            }
            // 保留删除前已接单的目录代次；同名重加会淘汰该代次。
            version.is_some() || route.active != 0
        });
        for node in nodes.values_mut() {
            node.eligible
                .retain(|model, grant| catalog.versions.get(model) == Some(&grant.version));
            if let Some(connection) = node.connection.as_mut() {
                connection.rejected.retain(|model, grant| {
                    catalog.versions.get(model) == Some(&grant.version)
                        || routes
                            .get(model)
                            .is_some_and(|route| route.version == grant.version)
                });
            }
        }
        previous.clone_from(&catalog.versions);
    }

    // 调度锁内登记，避免旧连接的补写覆盖迁移后的节点信息。
    fn register_usage(&self, id: Uuid, ip: &str, login: &str) -> Option<Instant> {
        if self.ledger.register(id, ip, login).is_ok() {
            tracing::info!(event = "codeagent_node_accounted", node = %id, ip, login, "节点用量登记成功");
            None
        } else {
            tracing::warn!(event = "codeagent_node_registration_deferred", node = %id, ip, login,
                retry_seconds = ACCOUNTING_BACKOFF.as_secs(), "节点用量登记失败，暂停调度并等待补登记");
            Some(self.clock.now() + ACCOUNTING_BACKOFF)
        }
    }

    pub(super) fn register(
        &self,
        generation: Uuid,
        mut advert: Advert,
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
                state.displaced.retain(|_, health| health.keep_on_move(now));
                if let Some(old) = state.nodes.remove(&id) {
                    if old.health.keep_on_move(now) {
                        state.displaced.insert(id, old.health);
                    }
                }
            }
        }
        // 注册声明只用于上线，不能授予调度资格；冷却跟随 UUID 而不是 IP。
        let registration_retry = self.register_usage(advert.id, ip, login);
        advert.models = Vec::new();
        if let Some(node) = state.nodes.get_mut(&advert.id) {
            node.health.reconnect();
            node.last_seen = now;
            ip.clone_into(&mut node.ip);
            login.clone_into(&mut node.login);
            node.connection = Some(Connection::new(generation, endpoint));
            node.eligible.clear();
            node.advert = advert;
            node.registration_retry = registration_retry;
        } else {
            let mut health = state.displaced.remove(&advert.id).unwrap_or_default();
            health.reconnect();
            state.nodes.insert(
                advert.id,
                Member {
                    advert,
                    eligible: HashMap::new(),
                    ip: ip.to_owned(),
                    login: login.to_owned(),
                    last_seen: now,
                    registration_retry,
                    connection: Some(Connection::new(generation, endpoint)),
                    health,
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
        node.update_advert(advert, now, self);
        true
    }

    pub(super) fn report(&self, generation: Uuid, mut report: Report) -> bool {
        let mut state = self.lock();
        let now = self.clock.now();
        let State { catalog, nodes, .. } = &mut *state;
        let Some(node) = nodes
            .get_mut(&report.advert.id)
            .filter(|node| node.online(now))
        else {
            return false;
        };
        let Some(connection) = node
            .connection
            .as_mut()
            .filter(|c| c.generation == generation)
        else {
            return false;
        };
        match connection.revision {
            Some(revision) if revision > report.revision => {
                node.last_seen = now;
                return true;
            }
            Some(revision) if revision == report.revision => (),
            _ => {
                connection.revision = Some(report.revision);
                connection.legacy = false;
                node.eligible.clear();
                for model in std::mem::take(&mut report.advert.models) {
                    let (Some(&version), Some(&proof)) =
                        (catalog.get(&model), report.proofs.get(&model))
                    else {
                        continue;
                    };
                    if report.versions.get(&model) == Some(&version)
                        && proof <= report.revision
                        && connection
                            .rejected
                            .get(&model)
                            .is_none_or(|rejected| proof > rejected.proof)
                    {
                        node.eligible.insert(model, Grant { version, proof });
                    }
                }
            }
        }
        node.update_advert(report.advert, now, self);
        true
    }

    pub(super) fn legacy(&self, generation: Uuid, id: Uuid) -> bool {
        let mut state = self.lock();
        let now = self.clock.now();
        let Some(connection) = state
            .nodes
            .get_mut(&id)
            .filter(|node| node.online(now))
            .and_then(|node| node.connection.as_mut())
            .filter(|c| c.generation == generation)
        else {
            return false;
        };
        if connection.revision.is_none() {
            connection.legacy = true;
        }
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
            .filter(|node| node.grant(model).is_some() && node.selectable(now))
            .count()
    }

    pub(super) fn cooldown(&self, id: Uuid) -> u64 {
        self.lock()
            .nodes
            .get(&id)
            .map_or(0, |node| node.health.left(self.clock.now()))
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
                let legacy = node.connection.as_ref().is_some_and(|c| c.legacy);
                let qualified = !node.eligible.is_empty();
                let selectable = qualified && node.selectable(now);
                let active = if connected { node.load() } else { 0 };
                online += usize::from(connected);
                available += usize::from(selectable);
                let cooldown = node.health.left(now);
                let last = now.saturating_duration_since(node.last_seen).as_secs();
                let status = if !connected {
                    "离线"
                } else if legacy {
                    "待升级"
                } else if node.registration_retry.is_some() {
                    "等待用量登记"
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
                } else if !qualified {
                    "暂无可贡献模型"
                } else if node.health.recovery.is_some() {
                    "等待恢复试探"
                } else if active >= node.advert.capacity {
                    "已满载"
                } else {
                    "就绪"
                };
                let reason = if !connected && node.connection.is_some() {
                    "心跳已过期"
                } else if !connected {
                    "节点连接已断开"
                } else if legacy {
                    "旧版共享节点，升级并验证模型后才能接单"
                } else if node.registration_retry.is_some() {
                    "中心用量登记失败，等待重试"
                } else if node.advert.limited {
                    Fault::Limited.message()
                } else if node.health.quota_wait(now).is_some() {
                    Fault::Quota(None).message()
                } else if let Some(fault) = node.health.reason {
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

    fn reserve<'a>(
        &'a self,
        candidates: &BTreeSet<Uuid>,
        model: &'a str,
        version: Uuid,
        switched: bool,
    ) -> Result<Slot<'a>, Fault> {
        let mut state = self.lock();
        let now = self.clock.now();
        if *state.catalog.get(model).ok_or(Fault::UnknownModel)? != version {
            return Err(Fault::Busy);
        }
        if candidates.is_empty() {
            return Err(no_candidate(&state, model, now));
        }
        let State { nodes, routes, .. } = &mut *state;
        // 记录跟随模型和机器，重连不清零。窗口过期不影响在途占位。
        let route = routes
            .entry(model.to_owned())
            .or_insert_with(|| ModelRoute {
                version,
                ..ModelRoute::default()
            });
        route.recent.retain(|_, times| {
            while times
                .front()
                .is_some_and(|&t| now.duration_since(t) >= ROUTING_WINDOW)
            {
                times.pop_front();
            }
            !times.is_empty()
        });
        let Some((node, grant)) = nodes
            .values_mut()
            .filter_map(|node| {
                if candidates.contains(&node.advert.id) && node.selectable(now) {
                    node.grant(model).map(|grant| (node, grant))
                } else {
                    None
                }
            })
            .min_by_key(|(node, _)| {
                let id = node.advert.id;
                let count = route.recent.get(&id).map_or(0, VecDeque::len);
                (count, route.cursor.is_some_and(|cursor| id <= cursor), id)
            })
        else {
            return Err(no_candidate(&state, model, now));
        };
        let id = node.advert.id;
        let probe = node.health.quota.is_some();
        let connection = node.connection.as_mut().ok_or(Fault::Offline)?;
        connection.active += 1;
        connection.probe = probe;
        let slot = Slot {
            pool: self,
            model,
            grant,
            id,
            generation: connection.generation,
            endpoint: Arc::clone(&connection.endpoint),
            probe,
            recovery: false,
            round: node.health.round,
            refreshing: Cell::new(false),
        };
        route.active += 1;
        route.recent.entry(id).or_default().push_back(now);
        route.cursor = Some(id);
        state.stats.dispatched += 1;
        state.stats.switches += u64::from(switched);
        state.accelerated = false;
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
        let (version, mut candidates) = {
            let mut state = self.lock();
            let now = self.clock.now();
            state.stats.requests += 1;
            let version = *state.catalog.get(model).ok_or(Fault::UnknownModel)?;
            let candidates = state
                .nodes
                .iter()
                // 固定已加入的在线机器，不冻结并发、冷却或验证状态。
                .filter(|(_, node)| node.online(now))
                .map(|(&id, _)| id)
                .collect::<BTreeSet<_>>();
            (version, candidates)
        };
        let mut last_failure = None;
        loop {
            input.check(self.clock.now())?;
            let slot = self
                .reserve(&candidates, model, version, last_failure.is_some())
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
            let result = match self.attempt_with_refresh(&slot, &input, &mut output) {
                Ok(()) => Ok(()),
                Err(AttemptFault::Node(fault)) => Err(fault),
                Err(AttemptFault::Accounting) => return Err(Fault::Offline),
            };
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

    fn attempt_with_refresh(
        &self,
        slot: &Slot<'_>,
        input: &Input<'_>,
        output: &mut Output<'_>,
    ) -> Result<(), AttemptFault> {
        let result = self.attempt(slot, input, false, output);
        if result == Err(AttemptFault::Node(Fault::Auth)) && !output.committed {
            output.reset();
            self.attempt(slot, input, true, output)
        } else {
            result
        }
    }

    fn attempt(
        &self,
        slot: &Slot<'_>,
        input: &Input<'_>,
        retry: bool,
        output: &mut Output<'_>,
    ) -> Result<(), AttemptFault> {
        let now = self.clock.now();
        input.check(now)?;
        slot.start_attempt(retry, now)?;
        let id = Uuid::new_v4();
        let day = self.clock.day();
        let job = Job {
            request: input.request,
            proof: slot.grant.proof,
            attempt: id,
            day,
            body: input.body.clone(),
            retry,
            remaining_ms: u64::try_from(input.deadline.duration_since(now).as_millis())
                .unwrap_or(u64::MAX)
                .max(1),
        };
        if slot.recovery {
            tracing::info!(event = "codeagent_recovery_attempt", request_id = %input.request,
                attempt = %id, node = %slot.id, model = slot.model, retry,
                remaining_ms = job.remaining_ms, "分发恢复试探");
        }
        let phase = Cell::new(now + PHASE);
        let stopped = Cell::new(None);
        let rejected = Cell::new(None);
        let mut accounting_failed = false;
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
                    event @ (Event::Started | Event::StartedOn(_))
                        if !started && finished.is_none() =>
                    {
                        if let Err(fault) = active() {
                            stopped.set(Some(fault));
                            return false;
                        }
                        let started_day = match event {
                            Event::StartedOn(reported)
                                if reported == day || reported == self.clock.day() =>
                            {
                                reported
                            }
                            Event::StartedOn(reported) => {
                                tracing::warn!(event = "codeagent_attempt_day_rejected", attempt = %id,
                                    node = %slot.id, dispatch_day = day, started_day = reported,
                                    "节点上游尝试日期与中心不一致");
                                stopped.set(Some(Fault::Offline));
                                return false;
                            }
                            // 旧版节点未提供开始日期。
                            _ => day,
                        };
                        // 本机同步回调或远端流控确认都必须先成功登记，节点才会发出 POST。
                        let admission = if slot.recovery {
                            self.ledger.probe(id, slot.id, started_day, None)
                        } else {
                            self.ledger.begin(id, slot.id, input.employee, started_day)
                        };
                        if let Err(error) = admission {
                            accounting_failed = true;
                            stopped.set(Some(Fault::Offline));
                            tracing::warn!(event = "codeagent_attempt_not_admitted", attempt = %id,
                                request_id = %input.request, node = %slot.id, %error,
                                recovery = slot.recovery, "中心未能建账，不允许节点发起上游请求");
                            return false;
                        }
                        started = true;
                        if !slot.recovery {
                            self.lock().stats.started += 1;
                        }
                        phase.set(self.clock.now() + super::FIRST_OUTPUT_LIMIT);
                    }
                    Event::Usage(tokens) if started => {
                        Self::persist(&self.ledger.settle(id, slot.id, tokens));
                    }
                    Event::Finished(sample, fault) if finished.is_none() => {
                        if let (Some(Fault::Broken), Some(seconds)) = (fault, sample.retry_after) {
                            slot.protect_retry_after(seconds, self.clock.now());
                        }
                        if let Some(denial @ (Fault::Forbidden | Fault::UnknownModel)) = fault {
                            slot.reject(denial);
                        }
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
                                if super::gateway::has_output(&chunk) {
                                    phase.set(now + super::OUTPUT_IDLE_LIMIT);
                                }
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
        if accounting_failed {
            return Err(AttemptFault::Accounting);
        }
        // 总截止和客户端取消优先。已知拒绝不会因错误详情跨过阶段时限而变成可重试超时。
        let terminal_rejection = finished.is_some_and(|(_, fault)| {
            matches!(
                fault,
                Some(Fault::TooLarge(_) | Fault::Rate(_) | Fault::Quota(_))
            )
        });
        let fault = input.check(self.clock.now()).err().or_else(|| {
            rejected
                .get()
                .or(stopped.get())
                .or_else(|| if finished.is_some() { None } else { active().err() })
                .filter(|reason| *reason != Fault::Timeout || !terminal_rejection)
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
                (Some((sample, None)), _) if slot.recovery && (!sample.success || sample.cancelled) => Err(Fault::Broken),
                (Some((_, None)), _) if started => Ok(()),
                (_, Err(fault @ (Fault::Forbidden | Fault::UnknownModel))) => {
                    slot.reject(fault);
                    Err(fault)
                }
                (_, Err(fault)) => Err(if fault == Fault::Auth {
                    Fault::RefreshFailed
                } else {
                    fault
                }),
                _ => Err(Fault::Broken),
            },
            Err,
        );
        if started && !slot.recovery {
            let mut sample = finished.map_or_else(Sample::default, |(sample, _)| sample);
            sample.success &= result.is_ok();
            // 节点断线、阶段超时和节点自身停止不是客户端取消。
            sample.cancelled = fault == Some(Fault::Cancelled);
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
        result.map_err(AttemptFault::Node)
    }
}

#[derive(PartialEq, Eq)]
enum AttemptFault {
    Node(Fault),
    Accounting,
}

impl From<Fault> for AttemptFault {
    fn from(fault: Fault) -> Self {
        Self::Node(fault)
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

fn wait_until(now: Instant, seconds: u64, fallback: u64) -> Instant {
    now.checked_add(Duration::from_secs(seconds))
        .unwrap_or(now + Duration::from_secs(fallback))
}

fn seconds_left(until: Instant, now: Instant) -> u64 {
    let left = until.saturating_duration_since(now);
    left.as_secs() + u64::from(left.subsec_nanos() != 0)
}

fn no_candidate(state: &State, model: &str, now: Instant) -> Fault {
    recovery::log_unavailable(state, model, now);
    // 冷却期没有新尝试。仅当唯一匹配节点确实因上次故障冷却时才返回该原因。
    let mut matching = state
        .nodes
        .values()
        .filter(|node| node.grant(model).is_some())
        .peekable();
    let Some(first) = matching.next() else {
        return Fault::Busy;
    };
    if matching.peek().is_none()
        && first.online(now)
        && first.registration_retry.is_none()
        && first.advert.ready
        && !first.advert.limited
        && !first.refreshing()
        && first.load() < first.advert.capacity
        && first.health.quota_wait(now).is_none()
    {
        if let Some(c) = first
            .health
            .recovery
            .as_ref()
            .filter(|c| c.until > now || first.health.protected(now))
        {
            return c.fault;
        }
    }
    let mut wait = None;
    for node in std::iter::once(first).chain(matching) {
        // 在线节点明确达限时，已有在途请求仍可继续；满载不会掩盖额度结论。
        if !node.online(now) || node.registration_retry.is_some() {
            return Fault::Busy;
        }
        if node.advert.limited {
            continue;
        }
        let Some(seconds) = node.health.quota_wait(now) else {
            return Fault::Busy;
        };
        wait = Some(wait.map_or(seconds, |old: u64| old.min(seconds)));
    }
    Fault::Quota(wait)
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
