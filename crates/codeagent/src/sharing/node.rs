use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::{gateway, ledger::Ledger, token};
use super::{Advert, Catalog, Config, Endpoint, Event, Fault, Job, Report, Sample, Totals};
use crate::service_exit::{Intake, RefreshRound, Task, Work};

mod validation;
use validation::{Proof, Ticket, Validation};

const REFRESH_LIMIT: Duration = Duration::from_secs(60);
const PROBE_AUTH_COOLDOWN: Duration = Duration::from_secs(60);
const CANCEL_POLL: Duration = Duration::from_millis(20);
const CREDENTIAL_POLL: Duration = Duration::from_secs(1);
const RETRY_HANDOFF: Duration = Duration::from_secs(2);

pub(super) struct Node {
    pub(super) intake: Intake,
    id: Uuid,
    ledger: Arc<Ledger>,
    state: Mutex<State>,
}

struct State {
    config: Config,
    epoch: u64,
    active: HashMap<Uuid, u32>,
    // 只有确实收到认证拒绝并恢复成功的同一请求，才可在移除模型后继续原机重试。
    retries: HashMap<(Uuid, Uuid), Retry>,
    recovery: Arc<Recovery>,
    validation: Validation,
    credential_check: Option<Instant>,
    probe_refresh_after: Option<Instant>,
    automatic: bool,
    manual_active: usize,
}

struct Retry {
    model: String,
    deadline: Instant,
    hold_until: Instant,
    identity: u64,
    proof: Arc<Proof>,
}

impl State {
    fn load(&self, excluding: Option<Uuid>) -> u32 {
        let now = Instant::now();
        let active = self
            .active
            .iter()
            .filter(|(&id, _)| Some(id) != excluding)
            .map(|(_, &load)| load)
            .sum::<u32>();
        let handoff = self
            .retries
            .iter()
            .filter(|(&(id, _), retry)| {
                Some(id) != excluding
                    && now < retry.hold_until
                    && self.validation.allows_retry(&retry.model, &retry.proof)
            })
            .map(|_| 1_u32)
            .sum::<u32>();
        active + handoff + u32::from(self.automatic)
    }

    fn release(&mut self, generation: Uuid) {
        if let std::collections::hash_map::Entry::Occupied(mut load) = self.active.entry(generation)
        {
            if *load.get() == 1 {
                load.remove();
            } else {
                *load.get_mut() -= 1;
            }
        }
    }

    fn credential(&mut self, services: &impl Services) -> Result<String, Fault> {
        let credential = read_credential(services);
        self.credential_check = Some(Instant::now() + CREDENTIAL_POLL);
        if self.validation.observe(credential.as_deref().ok()) {
            self.retries.clear();
        }
        credential
    }
}

impl Node {
    pub(super) fn new(id: Uuid, ledger: Arc<Ledger>, config: Config, intake: Intake) -> Self {
        Self {
            intake,
            id,
            ledger,
            state: Mutex::new(State {
                config,
                epoch: 0,
                active: HashMap::new(),
                retries: HashMap::new(),
                recovery: Arc::default(),
                validation: Validation::default(),
                credential_check: None,
                probe_refresh_after: None,
                automatic: false,
                manual_active: 0,
            }),
        }
    }

    pub(super) fn update(&self, config: Config) {
        let mut state = lock(&self.state);
        if state.config.sharing && !config.sharing {
            state.epoch += 1;
            state.retries.clear();
            state.credential_check = None;
            state.probe_refresh_after = None;
            state.validation.catalog(Arc::default());
            state.validation.observe(None);
        }
        state.config = config;
    }

    pub(super) fn catalog(&self, catalog: Arc<Catalog>) {
        let mut state = lock(&self.state);
        if state.config.sharing {
            state.validation.catalog(catalog);
        }
    }

    pub(super) fn report(&self, generation: Uuid) -> Report {
        self.report_with(generation, &System)
    }

    fn report_with(&self, generation: Uuid, services: &impl Services) -> Report {
        let state = lock(&self.state);
        let limit = self.check_limit(&state, date_code(services.now().date()));
        let mut models = Vec::new();
        let mut versions = HashMap::new();
        let mut proofs = HashMap::new();
        for id in &state.validation.catalog.models {
            if let Some(proof) = state
                .validation
                .models
                .get(id)
                .and_then(validation::Model::proof)
            {
                models.push(id.clone());
                versions.insert(id.clone(), proof.version);
                proofs.insert(id.clone(), proof.revision);
            }
        }
        let refreshing = self.refreshing_with(&state);
        let advert = Advert {
            id: self.id,
            models,
            capacity: state.config.capacity,
            old_load: state.load(Some(generation)),
            ready: state.config.sharing
                && state.validation.credential.is_some()
                && !refreshing
                && limit != Err(Fault::Offline),
            limited: limit == Err(Fault::Limited),
            refreshing,
        };
        Report {
            advert,
            versions,
            proofs,
            revision: state.validation.revision,
        }
    }

    pub(super) fn states(&self) -> HashMap<String, String> {
        lock(&self.state)
            .validation
            .models
            .iter()
            .map(|(id, model)| (id.clone(), model.label()))
            .collect()
    }

    pub(super) fn drive(self: &Arc<Self>) {
        self.drive_with(&System);
    }

    fn drive_with(self: &Arc<Self>, services: &impl Services) {
        let Some((task, token, today)) = self.prepare_probe(Instant::now(), services) else {
            return;
        };
        let services = services.clone();
        if thread::Builder::new()
            .name("codeagent-verify".into())
            .spawn(move || task.run(&token, today, &services))
            .is_err()
        {
            tracing::warn!(
                event = "codeagent_validation_spawn_failed",
                "无法启动本机模型验证"
            );
        }
    }

    fn prepare_probe(
        self: &Arc<Self>,
        now: Instant,
        services: &impl Services,
    ) -> Option<(Automatic, String, i32)> {
        let mut state = lock(&self.state);
        if !state.config.sharing
            || (state.validation.models.is_empty() && state.manual_active == 0)
            || self.refreshing_with(&state)
        {
            return None;
        }
        let mut fresh = None;
        if state.credential_check.is_none_or(|due| now >= due) {
            fresh = state.credential(services).ok();
        }
        if state.automatic || state.load(None) >= state.config.capacity {
            return None;
        }
        state.validation.next(now)?;
        let today = date_code(services.now().date());
        self.check_limit(&state, today).ok()?;
        let token = match fresh {
            Some(token) => token,
            None if state.validation.credential.is_some() => state.credential(services).ok()?,
            None => return None,
        };
        let id = state.validation.next(now)?.to_owned();
        let work = self.intake.start(Task::Node)?;
        let ticket = state.validation.begin(id)?;
        let recovery = (!ticket.auth_recheck
            && state.probe_refresh_after.is_none_or(|due| now >= due))
        .then(|| Arc::clone(&state.recovery));
        state.automatic = true;
        Some((
            Automatic {
                node: Arc::clone(self),
                ticket,
                recovery,
                _work: work,
            },
            token,
            today,
        ))
    }

    pub(super) fn manual(self: &Arc<Self>, model: &str) -> Result<(), Fault> {
        self.manual_with(model, &System)
    }

    fn manual_with(&self, model: &str, services: &impl Services) -> Result<(), Fault> {
        let (token, ticket, epoch, identity) = {
            let mut state = lock(&self.state);
            if !state.config.sharing {
                return Err(Fault::Offline);
            }
            let token = state.credential(services)?;
            state.manual_active += 1;
            (
                token,
                state.validation.begin(model.to_owned()),
                state.epoch,
                state.validation.identity,
            )
        };
        let _manual = Manual(self);
        let _span = tracing::info_span!("codeagent_manual_probe", %model).entered();
        let cancel = || {
            let state = lock(&self.state);
            state.epoch != epoch
                || state.validation.identity != identity
                || ticket
                    .as_ref()
                    .is_some_and(|ticket| !state.validation.checking(ticket))
        };
        let result = services.probe(
            model,
            &token,
            Instant::now() + super::REQUEST_LIMIT,
            &mut |_| true,
            &cancel,
        );
        let mut state = lock(&self.state);
        if state.epoch != epoch || state.validation.identity != identity {
            return Err(Fault::Cancelled);
        }
        if let Some(ticket) = ticket {
            if !Self::apply_probe(&mut state, &ticket, result, services) {
                return Err(Fault::Cancelled);
            }
        }
        result
    }

    fn apply_probe(
        state: &mut State,
        ticket: &Ticket,
        result: Result<(), Fault>,
        services: &impl Services,
    ) -> bool {
        if !state.validation.checking(ticket) {
            return false;
        }
        // 即使没有下一次轮询，也不采纳本机换账号后才返回的验证结果。
        let identity = state.validation.identity;
        let _ = state.credential(services);
        if state.validation.identity != identity {
            return false;
        }
        state.validation.end(ticket, result, Instant::now());
        true
    }

    pub(super) fn endpoint(self: &Arc<Self>, generation: Uuid) -> Arc<dyn Endpoint> {
        Arc::new(Connection {
            node: Arc::clone(self),
            generation,
        })
    }

    pub(super) fn active(&self) -> u32 {
        lock(&self.state).load(None)
    }

    pub(super) fn refreshing(&self) -> bool {
        self.refreshing_with(&lock(&self.state))
    }

    fn refreshing_with(&self, state: &State) -> bool {
        state.recovery.refreshing() || self.intake.refresh_requested()
    }

    pub(super) fn idle(&self) -> bool {
        let state = lock(&self.state);
        state.active.is_empty()
            && !state.automatic
            && state.manual_active == 0
            && !state.recovery.refreshing()
    }

    fn enabled(&self, epoch: u64) -> bool {
        let state = lock(&self.state);
        state.config.sharing && state.epoch == epoch
    }

    fn check_limit(&self, state: &State, today: i32) -> Result<(), Fault> {
        if self.ledger.local_write_failed(today) {
            return Err(Fault::Offline);
        }
        let Some(limit) = state.config.daily_limit else {
            return Ok(());
        };
        let (used, _) = self.ledger.today(today).map_err(|_| Fault::Offline)?;
        if used >= limit {
            return Err(Fault::Limited);
        }
        Ok(())
    }

    fn acquire(
        &self,
        generation: Uuid,
        day: i32,
        job: &Job,
        model: &str,
        services: &impl Services,
    ) -> Result<(Permit<'_>, String), Fault> {
        let mut state = lock(&self.state);
        if !state.config.sharing {
            return Err(Fault::Offline);
        }
        // 消费原请求预留的并发位，再重新检查当前额度和并发配置。
        let retry = if job.retry {
            state.retries.remove(&(generation, job.request))
        } else {
            None
        };
        self.check_limit(&state, day)?;
        if self.refreshing_with(&state) || state.load(None) >= state.config.capacity {
            return Err(Fault::Busy);
        }
        let token = state.credential(services)?;
        let current = state
            .validation
            .models
            .get(model)
            .and_then(validation::Model::proof);
        let identity = state.validation.identity;
        let proof = if job.retry {
            let retry = retry
                .filter(|r| {
                    r.model == model
                        && r.identity == identity
                        && Instant::now() < r.deadline
                        && r.proof.revision == job.proof
                        && state.validation.allows_retry(model, &r.proof)
                })
                .ok_or(Fault::Busy)?;
            current.cloned().unwrap_or(retry.proof)
        } else {
            // 中心目录可能仍有该项，但本机没有资格；并非网关报告模型不存在。
            current
                .filter(|proof| proof.revision == job.proof)
                .cloned()
                .ok_or(Fault::Busy)?
        };
        *state.active.entry(generation).or_default() += 1;
        Ok((
            Permit {
                node: self,
                generation,
                epoch: state.epoch,
                identity,
                proof,
                recovery: Arc::clone(&state.recovery),
                held: true,
            },
            token,
        ))
    }

    fn start_day(&self, prepared: i32, services: &impl Services) -> Result<i32, Fault> {
        // 网关连接可能跨日，发送前按当前日期和配置重新准入，之后不再改日。
        let state = lock(&self.state);
        let day = date_code(services.now().date());
        let result = self.check_limit(&state, day);
        if prepared != day || result.is_err() {
            tracing::info!(
                event = "codeagent_send_admission",
                prepared,
                day,
                ?result,
                "发送上游请求前复核本机共享额度"
            );
        }
        result.map(|()| day)
    }

    fn confirm_send_day(
        &self,
        day: i32,
        services: &impl Services,
        emit: &mut dyn FnMut(Event) -> bool,
    ) -> Result<i32, Fault> {
        // 中心建账确认可能跨午夜。只允许更正同一尝试一次，确认期间仍未发出 POST。
        let current = self.start_day(day, services)?;
        if current != day {
            if !emit(Event::StartedOn(current)) {
                return Err(Fault::Cancelled);
            }
            if self.start_day(current, services)? != current {
                return Err(Fault::Offline);
            }
        }
        Ok(current)
    }

    fn settle(&self, attempt: Uuid, today: i32, usage: Option<Totals>) {
        // 与取得许可串行；用量到达后不可再根据较旧的账目接单。
        let _state = lock(&self.state);
        let _ = self.ledger.local(attempt, today, usage);
    }

    fn execute(
        self: &Arc<Self>,
        generation: Uuid,
        job: &Job,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
        services: &impl Services,
    ) -> Result<(), Fault> {
        let _span = tracing::info_span!(
            "codeagent_node_attempt",
            request_id = %job.request,
            attempt = %job.attempt,
            node = %self.id,
            retry = job.retry
        )
        .entered();
        let deadline =
            Instant::now() + Duration::from_millis(job.remaining_ms).min(super::REQUEST_LIMIT);
        if let Some(fault) = interrupted(cancel, deadline) {
            return Err(fault);
        }
        let now = services.now();
        let today = date_code(now.date());
        if job.day != today {
            // 中心分发与节点收到请求之间可能跨午夜；不接受任意历史或未来日期。
            let midnight = now.date().and_time(chrono::NaiveTime::MIN);
            let previous_day = now.date().pred_opt().map(date_code);
            if previous_day != Some(job.day) || now - midnight >= TimeDelta::seconds(300) {
                return Err(Fault::Offline);
            }
        }
        let model = job
            .body
            .get("model")
            .and_then(Value::as_str)
            .ok_or(Fault::Invalid)?;
        let attempt_started = Instant::now();
        let (mut permit, token) = self.acquire(generation, today, job, model, services)?;
        let epoch = permit.epoch;
        let stop = || cancel() || !self.enabled(epoch);
        if let Some(fault) = interrupted(&stop, deadline) {
            return Err(fault);
        }

        let mut send_day = Ok(today);
        let mut admitted = false;
        let (sample, mut fault) = services.call(
            &job.body,
            &token,
            deadline,
            &mut |event| match event {
                Event::Started => {
                    send_day = self.start_day(today, services).and_then(|day| {
                        if !emit(Event::StartedOn(day)) {
                            return Err(Fault::Cancelled);
                        }
                        admitted = true;
                        self.confirm_send_day(day, services, emit)
                    });
                    let Ok(today) = send_day else {
                        return false;
                    };
                    self.settle(job.attempt, today, None);
                    true
                }
                Event::Usage(usage) => {
                    let Ok(day) = send_day else {
                        return false;
                    };
                    self.settle(job.attempt, day, Some(usage));
                    emit(Event::Usage(usage))
                }
                event => emit(event),
            },
            &stop,
        );

        if admitted && send_day == Err(Fault::Offline) {
            // 与 POST 之后的真实离线区分；不能让中心把拒发登记为失败调用和缺失用量。
            drop(permit);
            return finish(
                emit,
                Sample { not_sent: true, ..Sample::default() },
                Some(Fault::Offline),
            );
        }
        send_day?;
        if let Some(reason @ (Fault::Forbidden | Fault::UnknownModel)) = fault {
            lock(&self.state)
                .validation
                .revoke(model, permit.identity, &permit.proof, reason);
        }

        if fault == Some(Fault::Auth) && !job.retry {
            if interrupted(&stop, deadline).is_none() && !emit(Event::Refreshing) {
                return Err(Fault::Cancelled);
            }
            if let Some(reason) = interrupted(&stop, deadline) {
                fault = Some(reason);
            } else {
                let waiter = permit
                    .recovery
                    .join(self, epoch, permit.identity, attempt_started, services);
                let result = match waiter.and_then(|waiter| waiter.wait(&stop, deadline)) {
                    Ok(identity) => interrupted(&stop, deadline)
                        .unwrap_or_else(|| permit.handoff(job.request, model, deadline, identity)),
                    Err(fault) => fault,
                };
                drop(permit);
                let sent = finish(emit, sample, Some(result));
                if result == Fault::Auth && sent.is_err() {
                    lock(&self.state).retries.remove(&(generation, job.request));
                }
                return sent;
            }
        }
        drop(permit);
        finish(emit, sample, fault)
    }
}

pub(super) fn probe(model: &str) -> Result<(), Fault> {
    let token = read_credential(&System)?;
    System.probe(
        model,
        &token,
        Instant::now() + super::REQUEST_LIMIT,
        &mut |_| true,
        &|| false,
    )
}

fn read_credential(services: &impl Services) -> Result<String, Fault> {
    services
        .token()
        .ok()
        .filter(|token| !token.trim().is_empty() && !token.bytes().any(|c| c.is_ascii_control()))
        .ok_or(Fault::NoCredential)
}

struct Manual<'a>(&'a Node);

impl Drop for Manual<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).manual_active -= 1;
    }
}

struct Automatic {
    node: Arc<Node>,
    ticket: Ticket,
    recovery: Option<Arc<Recovery>>,
    _work: Work,
}

impl Automatic {
    fn run(&self, token: &str, today: i32, services: &impl Services) {
        let attempt = Uuid::new_v4();
        let _span = tracing::info_span!("codeagent_automatic_probe", %attempt).entered();
        let attempt_started = Instant::now();
        let mut send_day = Ok(today);
        let result = services.probe(
            &self.ticket.model,
            token,
            Instant::now() + super::REQUEST_LIMIT,
            &mut |event| {
                match event {
                    Event::Started => {
                        send_day = self.node.start_day(today, services);
                        let Ok(day) = send_day else {
                            return false;
                        };
                        self.node.settle(attempt, day, None);
                    }
                    Event::Usage(usage) => {
                        let Ok(day) = send_day else {
                            return false;
                        };
                        self.node.settle(attempt, day, Some(usage));
                    }
                    _ => (),
                }
                true
            },
            &|| !lock(&self.node.state).validation.checking(&self.ticket),
        );
        if send_day.is_err() {
            lock(&self.node.state).validation.defer(&self.ticket);
        } else if result == Err(Fault::Auth) {
            self.recover_auth(attempt_started, services);
        } else {
            Node::apply_probe(&mut lock(&self.node.state), &self.ticket, result, services);
        }
    }

    fn recover_auth(&self, attempt_started: Instant, services: &impl Services) {
        let (recovery, epoch, identity) = {
            let mut state = lock(&self.node.state);
            if !state.validation.checking(&self.ticket) {
                return;
            }
            let Some(recovery) = &self.recovery else {
                let due = Instant::now() + PROBE_AUTH_COOLDOWN;
                state.validation.retry_auth(&self.ticket, Fault::Auth, due, false);
                tracing::warn!(event = "codeagent_validation_auth_cooldown", model = %self.ticket.model,
                    "自动验证认证仍被拒绝，冷却后复验");
                return;
            };
            (recovery, state.epoch, state.validation.identity)
        };
        let cancel = || {
            let state = lock(&self.node.state);
            state.epoch != epoch
                || (state.validation.identity == identity && !state.validation.checking(&self.ticket))
        };
        let restored = recovery
            .join(&self.node, epoch, identity, attempt_started, services)
            .and_then(|waiter| waiter.wait(&cancel, Instant::now() + REFRESH_LIMIT));
        let mut state = lock(&self.node.state);
        if state.epoch != epoch {
            return;
        }
        let now = Instant::now();
        let due = now + PROBE_AUTH_COOLDOWN;
        state.probe_refresh_after = Some(due);
        let recovered = restored.is_ok();
        let credential_changed = state.validation.identity != identity;
        if state.validation.checking(&self.ticket) {
            let (fault, at) = if recovered {
                (Fault::Auth, now)
            } else {
                (Fault::RefreshFailed, due)
            };
            state.validation.retry_auth(&self.ticket, fault, at, recovered);
        } else if credential_changed && restored == Ok(state.validation.identity) {
            // 新凭据重排目录；只给引发刷新、仍属同代目录的模型保留复验标记。
            state.validation.mark_auth_recheck(&self.ticket);
        }
        tracing::info!(event = "codeagent_validation_auth_recovery", model = %self.ticket.model,
            result = ?restored, credential_changed, "自动验证凭据恢复结束");
    }
}

impl Drop for Automatic {
    fn drop(&mut self) {
        let mut state = lock(&self.node.state);
        state.automatic = false;
        // 若未能启动线程，归还并发且让待测项在退避后继续。
        state
            .validation
            .end(&self.ticket, Err(Fault::Offline), Instant::now());
    }
}

struct Connection {
    node: Arc<Node>,
    generation: Uuid,
}

impl Endpoint for Connection {
    fn execute(
        &self,
        job: Job,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault> {
        self.node
            .execute(self.generation, &job, emit, cancel, &System)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        lock(&self.node.state)
            .retries
            .retain(|&(id, _), _| id != self.generation);
    }
}

struct Permit<'a> {
    node: &'a Node,
    generation: Uuid,
    epoch: u64,
    identity: u64,
    proof: Arc<Proof>,
    recovery: Arc<Recovery>,
    held: bool,
}

impl Permit<'_> {
    fn handoff(&mut self, request: Uuid, model: &str, deadline: Instant, identity: u64) -> Fault {
        let mut state = lock(&self.node.state);
        let now = Instant::now();
        state
            .retries
            .retain(|_, retry| retry.deadline > now && !retry.proof.revoked());
        if state.epoch != self.epoch
            || state.validation.identity != identity
            || !state.validation.allows_retry(model, &self.proof)
            || state.retries.len() >= 256
        {
            return Fault::RefreshFailed;
        }
        // 刷新期间始终持有本机名额。认证结果发出后短暂预留给下一帧；
        // 若对端不再重试则自动释放并发，但原请求的认证恢复票仍遵守总截止时间。
        state.release(self.generation);
        self.held = false;
        state.retries.insert(
            (self.generation, request),
            Retry {
                model: model.to_owned(),
                deadline,
                hold_until: deadline.min(now + RETRY_HANDOFF),
                identity,
                proof: Arc::clone(&self.proof),
            },
        );
        Fault::Auth
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if self.held {
            lock(&self.node.state).release(self.generation);
        }
    }
}

// 尝试在取得许可时绑定恢复代次。旧代仅由未结束的尝试和等待者持有，
// 结果公布后即使凭据未变，旧 401 也不会再次请求执行命令。
#[derive(Default)]
struct Recovery {
    phase: Mutex<Phase>,
    changed: Condvar,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Running {
        waiters: usize,
    },
    Complete(Option<u64>),
}

impl Recovery {
    fn refreshing(&self) -> bool {
        matches!(*lock(&self.phase), Phase::Running { .. })
    }

    fn join(
        self: &Arc<Self>,
        node: &Arc<Node>,
        epoch: u64,
        identity: u64,
        attempt_started: Instant,
        services: &impl Services,
    ) -> Result<Waiter, Fault> {
        let overlapping = {
            // 与新尝试读取凭据、绑定恢复代次共用一次短暂的状态锁。
            let mut state = lock(&node.state);
            let mut phase = lock(&self.phase);
            match &mut *phase {
                Phase::Idle => {
                    if state.epoch != epoch {
                        return Err(Fault::RefreshFailed);
                    }
                    let overlapping = node.intake.overlapping_refresh(attempt_started);
                    // 旧凭据只允许复用已发起的刷新，不能为新账号启动命令。
                    if (state.credential(services).is_err()
                        || state.validation.identity != identity)
                        && overlapping.is_none()
                    {
                        return Err(Fault::RefreshFailed);
                    }
                    *phase = Phase::Running { waiters: 1 };
                    overlapping
                }
                Phase::Running { waiters } => {
                    *waiters += 1;
                    return Ok(Waiter(Arc::clone(self)));
                }
                Phase::Complete(_) => return Ok(Waiter(Arc::clone(self))),
            }
        };

        let completion = Completion {
            node: Arc::clone(node),
            recovery: Arc::clone(self),
            identity: None,
            _work: node.intake.continuation(Task::Node),
        };
        let services = services.clone();
        let deadline = Instant::now() + REFRESH_LIMIT;
        if thread::Builder::new()
            .name("codeagent-refresh".to_owned())
            .spawn(move || completion.run(epoch, deadline, attempt_started, overlapping, &services))
            .is_err()
        {
            tracing::warn!("CodeAgent 无法启动共享凭据恢复等待线程");
        }
        Ok(Waiter(Arc::clone(self)))
    }
}

struct Completion {
    node: Arc<Node>,
    recovery: Arc<Recovery>,
    identity: Option<u64>,
    _work: Work,
}

impl Completion {
    fn run(
        mut self,
        epoch: u64,
        deadline: Instant,
        attempt_started: Instant,
        overlapping: Option<Arc<RefreshRound>>,
        services: &impl Services,
    ) {
        let stop = || {
            Instant::now() >= deadline
                || !self.node.enabled(epoch)
                || matches!(*lock(&self.recovery.phase), Phase::Running { waiters: 0 })
        };
        let refreshed = !stop()
            && match overlapping {
                Some(round) => wait_refresh(&self.node.intake, &round, &stop),
                None => services.refresh(&self.node.intake, attempt_started, &stop),
            };
        if refreshed && !stop() {
            let mut state = lock(&self.node.state);
            if state.epoch == epoch && state.credential(services).is_ok() {
                self.identity = Some(state.validation.identity);
            }
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        let mut state = lock(&self.node.state);
        *lock(&self.recovery.phase) = Phase::Complete(self.identity);
        state.recovery = Arc::default();
        self.recovery.changed.notify_all();
    }
}

struct Waiter(Arc<Recovery>);

impl Waiter {
    fn wait(self, cancel: &dyn Fn() -> bool, total: Instant) -> Result<u64, Fault> {
        let limit = Instant::now() + REFRESH_LIMIT;
        loop {
            if let Some(reason) = interrupted(cancel, total) {
                return Err(reason);
            }
            let phase = lock(&self.0.phase);
            if let Phase::Complete(identity) = *phase {
                return identity.ok_or(Fault::RefreshFailed);
            }
            let now = Instant::now();
            if now >= limit {
                return Err(Fault::RefreshFailed);
            }
            let delay = total
                .min(limit)
                .saturating_duration_since(now)
                .min(CANCEL_POLL);
            drop(self.0.changed.wait_timeout(phase, delay));
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Phase::Running { waiters } = &mut *lock(&self.0.phase) {
            *waiters -= 1;
        }
    }
}

fn interrupted(cancel: &dyn Fn() -> bool, deadline: Instant) -> Option<Fault> {
    if Instant::now() >= deadline {
        Some(Fault::Deadline)
    } else if cancel() {
        Some(Fault::Cancelled)
    } else {
        None
    }
}

fn finish(
    emit: &mut dyn FnMut(Event) -> bool,
    sample: Sample,
    fault: Option<Fault>,
) -> Result<(), Fault> {
    if emit(Event::Finished(sample, fault)) {
        Ok(())
    } else {
        Err(Fault::Cancelled)
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn date_code(date: NaiveDate) -> i32 {
    date.year() * 10_000 + date.month().cast_signed() * 100 + date.day().cast_signed()
}

trait Services: Clone + Send + 'static {
    fn now(&self) -> NaiveDateTime;
    fn token(&self) -> Result<String, String>;
    fn refresh(&self, intake: &Intake, attempt_started: Instant, cancel: &dyn Fn() -> bool) -> bool;
    fn probe(
        &self,
        model: &str,
        token: &str,
        deadline: Instant,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault>;
    fn call(
        &self,
        body: &Value,
        token: &str,
        deadline: Instant,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> (Sample, Option<Fault>);
}

#[derive(Clone, Copy)]
struct System;

impl Services for System {
    fn now(&self) -> NaiveDateTime {
        Utc::now().naive_utc() + TimeDelta::hours(8)
    }

    fn token(&self) -> Result<String, String> {
        token()
    }

    fn refresh(&self, intake: &Intake, attempt_started: Instant, cancel: &dyn Fn() -> bool) -> bool {
        wait_refresh(intake, &intake.refresh_after(attempt_started), cancel)
    }

    fn probe(
        &self,
        model: &str,
        token: &str,
        deadline: Instant,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), Fault> {
        gateway::probe(model, token, deadline, emit, cancel)
    }

    fn call(
        &self,
        body: &Value,
        token: &str,
        deadline: Instant,
        emit: &mut dyn FnMut(Event) -> bool,
        cancel: &dyn Fn() -> bool,
    ) -> (Sample, Option<Fault>) {
        gateway::call(body, token, deadline, emit, cancel)
    }
}

fn wait_refresh(intake: &Intake, round: &RefreshRound, cancel: &dyn Fn() -> bool) -> bool {
    while !cancel() && !intake.stopping() {
        if let Some(success) = round.get() {
            return *success;
        }
        thread::sleep(CANCEL_POLL);
    }
    false
}

#[cfg(test)]
mod tests;
