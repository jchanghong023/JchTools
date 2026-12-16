use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::{gateway, ledger::Ledger, refresh, token};
use super::{Advert, Config, Endpoint, Event, Fault, Job, Sample, Totals};

const REQUEST_LIMIT: Duration = Duration::from_secs(300);
const REFRESH_LIMIT: Duration = Duration::from_secs(60);
const CANCEL_POLL: Duration = Duration::from_millis(20);

pub(super) struct Node {
    id: Uuid,
    ledger: Arc<Ledger>,
    state: Mutex<State>,
}

struct State {
    config: Config,
    epoch: u64,
    active: HashMap<Uuid, u32>,
    // 只有确实收到认证拒绝并恢复成功的同一请求，才可在移除模型后继续原机重试。
    retries: HashMap<(Uuid, Uuid), (String, Instant)>,
    recovery: Arc<Recovery>,
    storage_failed_day: Option<i32>,
}

impl Node {
    pub(super) fn new(id: Uuid, ledger: Arc<Ledger>, config: Config) -> Self {
        Self {
            id,
            ledger,
            state: Mutex::new(State {
                config,
                epoch: 0,
                active: HashMap::new(),
                retries: HashMap::new(),
                recovery: Arc::default(),
                storage_failed_day: None,
            }),
        }
    }

    pub(super) fn update(&self, config: Config) {
        let mut state = lock(&self.state);
        if state.config.sharing != config.sharing {
            state.epoch += 1;
            state.retries.clear();
        }
        state.config = config;
    }

    pub(super) fn advert(&self, generation: Uuid) -> Advert {
        self.advert_with(generation, &System)
    }

    fn advert_with(&self, generation: Uuid, services: &impl Services) -> Advert {
        let state = lock(&self.state);
        let limit = self.check_limit(&state, date_code(services.now().date()));
        let mut advert = Advert {
            id: self.id,
            models: state.config.models.clone(),
            capacity: state.config.capacity,
            old_load: state
                .active
                .iter()
                .filter(|(&id, _)| id != generation)
                .map(|(_, &load)| load)
                .sum(),
            ready: state.config.sharing && limit != Err(Fault::Offline),
            limited: limit == Err(Fault::Limited),
            refreshing: state.recovery.refreshing(),
        };
        drop(state);
        advert.ready = advert.ready && services.token().is_ok();
        advert
    }

    pub(super) fn endpoint(self: &Arc<Self>, generation: Uuid) -> Arc<dyn Endpoint> {
        Arc::new(Connection {
            node: Arc::clone(self),
            generation,
        })
    }

    pub(super) fn active(&self) -> u32 {
        lock(&self.state).active.values().sum()
    }

    pub(super) fn refreshing(&self) -> bool {
        lock(&self.state).recovery.refreshing()
    }

    pub(super) fn idle(&self) -> bool {
        let state = lock(&self.state);
        state.active.is_empty() && !state.recovery.refreshing()
    }

    fn enabled(&self, epoch: u64) -> bool {
        let state = lock(&self.state);
        state.config.sharing && state.epoch == epoch
    }

    fn check_limit(&self, state: &State, today: i32) -> Result<(), Fault> {
        let Some(limit) = state.config.daily_limit else {
            return Ok(());
        };
        if state
            .storage_failed_day
            .is_some_and(|failed| failed >= today)
        {
            return Err(Fault::Offline);
        }
        let (used, _) = self.ledger.today(today).map_err(|_| Fault::Offline)?;
        if used >= limit {
            return Err(Fault::Limited);
        }
        Ok(())
    }

    fn acquire(
        &self,
        generation: Uuid,
        today: i32,
        job: &Job,
        services: &impl Services,
    ) -> Result<(Permit<'_>, String), Fault> {
        let mut state = lock(&self.state);
        if !state.config.sharing {
            return Err(Fault::Offline);
        }
        self.check_limit(&state, today)?;
        if state.recovery.refreshing()
            || state.active.values().sum::<u32>() >= state.config.capacity
        {
            return Err(Fault::Busy);
        }
        let model = job
            .body
            .get("model")
            .and_then(Value::as_str)
            .ok_or(Fault::Invalid)?;
        let reserved = job.retry
            && state
                .retries
                .remove(&(generation, job.request))
                .is_some_and(|(name, until)| name == model && Instant::now() < until);
        if !reserved && !state.config.models.iter().any(|name| name == model) {
            return Err(Fault::UnknownModel);
        }
        let token = services.token().map_err(|_| Fault::NoCredential)?;
        *state.active.entry(generation).or_default() += 1;
        Ok((
            Permit {
                node: self,
                generation,
                epoch: state.epoch,
                recovery: Arc::clone(&state.recovery),
            },
            token,
        ))
    }

    fn settle(&self, attempt: Uuid, today: i32, usage: Option<Totals>) {
        // 与取得许可串行；用量到达后不可再根据较旧的账目接单。
        let mut state = lock(&self.state);
        if self.ledger.local(attempt, today, usage).is_err() {
            state.storage_failed_day = state.storage_failed_day.max(Some(today));
        }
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
        let deadline = Instant::now() + Duration::from_millis(job.remaining_ms).min(REQUEST_LIMIT);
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
        let (permit, token) = self.acquire(generation, today, job, services)?;
        let epoch = permit.epoch;
        let stop = || cancel() || !self.enabled(epoch);
        if let Some(fault) = interrupted(&stop, deadline) {
            return Err(fault);
        }

        let (sample, mut fault) = services.call(
            &job.body,
            &token,
            deadline,
            &mut |event| match event {
                Event::Started => {
                    if !emit(Event::Started) {
                        return false;
                    }
                    self.settle(job.attempt, job.day, None);
                    true
                }
                Event::Usage(usage) => {
                    self.settle(job.attempt, job.day, Some(usage));
                    emit(Event::Usage(usage))
                }
                event => emit(event),
            },
            &stop,
        );

        if fault == Some(Fault::Auth) && !job.retry {
            if interrupted(&stop, deadline).is_none() && !emit(Event::Refreshing) {
                return Err(Fault::Cancelled);
            }
            if let Some(reason) = interrupted(&stop, deadline) {
                fault = Some(reason);
            } else {
                let waiter = permit.recovery.join(self, epoch, services);
                drop(permit);
                let result = waiter.wait(&stop, deadline);
                if result == Fault::Auth {
                    let mut state = lock(&self.state);
                    state
                        .retries
                        .retain(|_, (_, until)| *until > Instant::now());
                    if state.epoch == epoch && state.retries.len() < 256 {
                        if let Some(model) = job.body["model"].as_str() {
                            state
                                .retries
                                .insert((generation, job.request), (model.to_owned(), deadline));
                        }
                    }
                }
                return finish(emit, sample, Some(result));
            }
        }
        drop(permit);
        finish(emit, sample, fault)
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

struct Permit<'a> {
    node: &'a Node,
    generation: Uuid,
    epoch: u64,
    recovery: Arc<Recovery>,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.node.state);
        if let std::collections::hash_map::Entry::Occupied(mut load) =
            state.active.entry(self.generation)
        {
            if *load.get() == 1 {
                load.remove();
            } else {
                *load.get_mut() -= 1;
            }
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
    Complete(bool),
}

impl Recovery {
    fn refreshing(&self) -> bool {
        matches!(*lock(&self.phase), Phase::Running { .. })
    }

    fn join(self: &Arc<Self>, node: &Arc<Node>, epoch: u64, services: &impl Services) -> Waiter {
        let leader = {
            // 与新尝试读取凭据、绑定恢复代次共用一次短暂的状态锁。
            let _admission = lock(&node.state);
            let mut phase = lock(&self.phase);
            match &mut *phase {
                Phase::Idle => {
                    *phase = Phase::Running { waiters: 1 };
                    true
                }
                Phase::Running { waiters } => {
                    *waiters += 1;
                    false
                }
                Phase::Complete(_) => false,
            }
        };

        if leader {
            let completion = Completion {
                node: Arc::clone(node),
                recovery: Arc::clone(self),
                success: false,
            };
            let services = services.clone();
            let deadline = Instant::now() + REFRESH_LIMIT;
            if thread::Builder::new()
                .name("codeagent-refresh".to_owned())
                .spawn(move || completion.run(epoch, deadline, &services))
                .is_err()
            {
                tracing::warn!("CodeAgent 无法启动共享凭据恢复等待线程");
            }
        }
        Waiter(Arc::clone(self))
    }
}

struct Completion {
    node: Arc<Node>,
    recovery: Arc<Recovery>,
    success: bool,
}

impl Completion {
    fn run(mut self, epoch: u64, deadline: Instant, services: &impl Services) {
        let stop = || {
            Instant::now() >= deadline
                || !self.node.enabled(epoch)
                || matches!(*lock(&self.recovery.phase), Phase::Running { waiters: 0 })
        };
        self.success = !stop() && services.refresh(&stop) && !stop();
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        let mut state = lock(&self.node.state);
        *lock(&self.recovery.phase) = Phase::Complete(self.success);
        state.recovery = Arc::default();
        self.recovery.changed.notify_all();
    }
}

struct Waiter(Arc<Recovery>);

impl Waiter {
    fn wait(self, cancel: &dyn Fn() -> bool, total: Instant) -> Fault {
        let limit = Instant::now() + REFRESH_LIMIT;
        loop {
            if let Some(reason) = interrupted(cancel, total) {
                return reason;
            }
            let phase = lock(&self.0.phase);
            if let Phase::Complete(success) = *phase {
                return if success {
                    Fault::Auth
                } else {
                    Fault::RefreshFailed
                };
            }
            let now = Instant::now();
            if now >= limit {
                return Fault::RefreshFailed;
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
    fn refresh(&self, cancel: &dyn Fn() -> bool) -> bool;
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

    fn refresh(&self, cancel: &dyn Fn() -> bool) -> bool {
        refresh(cancel)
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

#[cfg(test)]
mod tests;
