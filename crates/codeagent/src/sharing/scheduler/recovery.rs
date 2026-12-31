//! 中心用现有节点分派通道复验，不占用客户的分配次数。
use super::*;
use crate::service_exit::{Intake, Task};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

impl Pool {
    pub(in crate::sharing) fn recover_due(
        self: &Arc<Self>,
        stop: &Arc<AtomicBool>,
        intake: &Intake,
    ) -> Vec<JoinHandle<()>> {
        if stop.load(Ordering::Acquire) || intake.paused() {
            return Vec::new();
        }
        let now = self.clock.now();
        let mut state = self.lock();
        let available = state
            .nodes
            .values()
            .any(|n| !n.eligible.is_empty() && n.selectable(now));
        if available {
            state.accelerated = false;
        }
        let accelerate = !available && !state.accelerated;
        let mut due = Vec::new();
        let mut accelerated = false;
        for (&id, node) in &mut state.nodes {
            if node.eligible.is_empty() || !node.ready(now) || node.health.protected(now) {
                continue;
            }
            let Some(c) = node.health.recovery.as_mut() else {
                continue;
            };
            if accelerate && !matches!(c.fault, Fault::Rate(_)) {
                accelerated = true;
                c.until = c.until.min(now + Duration::from_secs(1));
                tracing::info!(event = "codeagent_recovery_accelerated", node = %id, round = node.health.round,
                    wait_ms = %c.until.saturating_duration_since(now).as_millis(), "全池不可用，加速恢复");
            }
            if c.until <= now {
                let model = node
                    .eligible
                    .get_key_value(&c.model)
                    .or_else(|| node.eligible.iter().next());
                if let (Some((model, &grant)), Some(conn)) = (model, node.connection.as_ref()) {
                    due.push((id, conn.generation, node.health.round, model.clone(), grant));
                }
            }
        }
        state.accelerated |= accelerated;
        drop(state);
        due.into_iter()
            .filter_map(|(id, generation, round, model, grant)| {
                let work = intake.start(Task::Center)?;
                let pool = Arc::clone(self);
                let stop = Arc::clone(stop);
                thread::Builder::new()
                    .name("sharing-recovery".into())
                    .spawn(move || {
                        let _work = work;
                        pool.recover(id, generation, round, &model, grant, &stop);
                    })
                    .map_err(|error| tracing::error!(event = "codeagent_recovery_spawn_failed", node = %id, %error, "恢复线程启动失败"))
                    .ok()
            })
            .collect()
    }

    fn recover(
        &self,
        id: Uuid,
        generation: Uuid,
        round: u64,
        model: &str,
        grant: Grant,
        stop: &AtomicBool,
    ) {
        let mut state = self.lock();
        let now = self.clock.now();
        let Some(node) = state.nodes.get_mut(&id) else {
            return;
        };
        if stop.load(Ordering::Acquire)
            || !node.ready(now)
            || node.health.round != round
            || node.grant(model) != Some(grant)
            || node.health.protected(now)
            || node.health.recovery.as_ref().is_none_or(|c| c.until > now)
        {
            return;
        }
        let Some(conn) = node
            .connection
            .as_mut()
            .filter(|c| c.generation == generation)
        else {
            return;
        };
        let probe_timeouts = node.health.probe_timeouts;
        let timeout = Duration::from_secs(if probe_timeouts >= 2 { 30 } else { 10 });
        conn.active += 1;
        conn.probe = true;
        let slot = Slot {
            pool: self,
            id,
            model,
            grant,
            round,
            generation: conn.generation,
            endpoint: Arc::clone(&conn.endpoint),
            probe: true,
            recovery: true,
            refreshing: Cell::new(false),
        };
        let route = state
            .routes
            .entry(model.to_owned())
            .or_insert_with(|| ModelRoute {
                version: grant.version,
                ..ModelRoute::default()
            });
        route.active += 1;
        drop(state);

        let mut body = crate::sharing::gateway::probe_body(model);
        body["stream"] = Value::Bool(true);
        let request = Uuid::new_v4();
        let input = Input {
            employee: "",
            request,
            body: &body,
            deadline: now + timeout,
            cancel: &|| stop.load(Ordering::Acquire),
        };
        tracing::info!(event = "codeagent_recovery_started", node = %id, model, round, %request,
            probe_timeouts, timeout_ms = %timeout.as_millis(), "开始恢复试探");
        let mut answer = crate::sharing::gateway::ProbeAnswer::default();
        let mut collect = |chunk: Value| {
            answer.observe(&chunk);
            true
        };
        let mut output = Output::new(ClientResponse::new(&body), None, &mut collect);
        let attempt = self.attempt_with_refresh(&slot, &input, &mut output);
        let end = self.clock.now();
        let mut state = self.lock();
        let Some(node) = slot.member(&mut state) else {
            tracing::info!(event = "codeagent_recovery_disconnected", node = %id, model, round, %request, "试探连接已断开或替换");
            return;
        };
        if node.health.round != round
            || !node.online(end)
            || node.grant(model) != Some(grant)
            || stop.load(Ordering::Acquire)
        {
            tracing::info!(event = "codeagent_recovery_discarded", node = %id, model, round, %request, "连接、资格或故障轮次已变化，丢弃试探结果");
            return;
        }
        let result = match attempt {
            Ok(()) if answer.valid() => Ok(()),
            Ok(()) => Err(Fault::Broken),
            Err(AttemptFault::Node(fault)) => Err(fault),
            Err(AttemptFault::Accounting) => {
                // 中心建账失败不计入节点故障轮次，也不能被全池加速提前重试。
                node.health.defer_retry(end + ACCOUNTING_BACKOFF);
                tracing::warn!(event = "codeagent_recovery_accounting_deferred", node = %id,
                    model, round, %request, wait_seconds = node.health.left(end), "恢复试探建账失败，延后重试");
                return;
            }
        };
        node.health.probe_timeouts = match result {
            Err(Fault::Timeout | Fault::Deadline) => probe_timeouts.saturating_add(1),
            _ => 0,
        };
        tracing::info!(event = "codeagent_recovery_completed", node = %id, model, round, %request, ?result,
            elapsed_ms = %end.saturating_duration_since(now).as_millis(), "恢复试探结束");
        match result {
            Ok(()) if !node.health.protected(end) => {
                node.health.recovery = None;
                node.health.clear_expired_protection(end);
                node.health.reason = None;
            }
            Ok(()) => (),
            Err(Fault::Limited) => node.limit(),
            Err(Fault::Quota(wait)) => node.quota(wait, end, model),
            Err(Fault::Deadline) => node.fail(Fault::Timeout, end, model),
            // 被拒绝的是中心内置短请求，不能将其参数错误归给后续客户。
            Err(Fault::Invalid | Fault::TooLarge(_)) => node.cool(Fault::Broken, end, model),
            Err(fault) => node.cool(fault, end, model),
        }
    }
}

pub(super) fn log_unavailable(state: &State, model: &str, now: Instant) {
    let mut reasons = BTreeMap::new();
    for node in state.nodes.values() {
        let reason = if !node.online(now) {
            "离线"
        } else if node.registration_retry.is_some() {
            "等待用量登记"
        } else if node.advert.limited {
            "达限"
        } else if node.grant(model).is_none() {
            "无资格"
        } else if node.refreshing() {
            "刷新中"
        } else if node.connection.as_ref().is_some_and(|c| c.probe) {
            "试探中"
        } else if !node.advert.ready {
            "未就绪"
        } else if node.load() >= node.advert.capacity {
            "满载"
        } else if !node.selectable(now) {
            "冷却中"
        } else {
            "本轮已排除"
        };
        *reasons.entry(reason).or_insert(0usize) += 1;
    }
    tracing::warn!(
        event = "codeagent_no_candidates",
        model,
        ?reasons,
        "共享节点不可用原因分布"
    );
}
