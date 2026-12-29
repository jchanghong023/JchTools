use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::{Arc, Catalog, Duration, Fault, HashMap, Instant, Uuid};

#[derive(Default)]
pub(super) struct Validation {
    pub(super) catalog: Arc<Catalog>,
    // 令牌不透明；无法从不同令牌安全确认同一账号，不记录、不上传。
    pub(super) credential: Option<String>,
    pub(super) identity: u64,
    pub(super) revision: u64,
    pub(super) models: HashMap<String, Model>,
}

#[derive(Default)]
pub(super) struct Model {
    stamp: u64,
    failures: u32,
    blocked: bool,
    auth_recheck: bool,
    phase: Phase,
}

#[derive(Default)]
enum Phase {
    #[default]
    Pending,
    Checking(Option<Arc<Proof>>),
    Passed(Arc<Proof>),
    Retry(Fault, Instant),
    Refused(Fault),
}

pub(super) struct Proof {
    pub(super) revision: u64,
    pub(super) version: Uuid,
    revoked: AtomicBool,
}

impl Proof {
    pub(super) fn revoked(&self) -> bool {
        self.revoked.load(Relaxed)
    }
}

pub(super) struct Ticket {
    pub(super) model: String,
    pub(super) auth_recheck: bool,
    version: Uuid,
    stamp: u64,
}

impl Validation {
    pub(super) fn catalog(&mut self, catalog: Arc<Catalog>) {
        if Arc::ptr_eq(&catalog, &self.catalog) || *catalog == *self.catalog {
            return;
        }
        if catalog.versions != self.catalog.versions {
            self.revision += 1;
            self.models
                .retain(|id, _| catalog.versions.get(id) == self.catalog.versions.get(id));
            for id in &catalog.models {
                if catalog.versions.contains_key(id) && !self.models.contains_key(id) {
                    self.models.insert(id.clone(), Model::default());
                }
            }
        }
        self.catalog = catalog;
    }

    pub(super) fn observe(&mut self, credential: Option<&str>) -> bool {
        if self.credential.as_deref() == credential {
            return false;
        }
        self.credential = credential.map(str::to_owned);
        self.identity += 1;
        self.revision += 1;
        for model in self.models.values_mut() {
            *model = Model::default();
        }
        true
    }

    pub(super) fn next(&self, now: Instant) -> Option<&str> {
        // 首次验证优先；到期重试按上次结束的代次轮转，不让慢模型反复抢占队首。
        let mut retry = None;
        let mut oldest = u64::MAX;
        for id in &self.catalog.models {
            let Some(model) = self.models.get(id) else {
                continue;
            };
            match model.phase {
                Phase::Pending => return Some(id),
                Phase::Retry(_, at) if now >= at && model.stamp < oldest => {
                    retry = Some(id.as_str());
                    oldest = model.stamp;
                }
                _ => (),
            }
        }
        retry
    }

    pub(super) fn defer(&mut self, ticket: &Ticket) {
        // 发送前额度变化，不算验证失败，解除限制即可重新安排。
        if let Some(model) = self
            .models
            .get_mut(&ticket.model)
            .filter(|m| m.stamp == ticket.stamp)
        {
            model.phase = Phase::Pending;
        }
    }

    pub(super) fn begin(&mut self, id: String) -> Option<Ticket> {
        let model = self.models.get_mut(&id)?;
        self.revision += 1;
        model.stamp = self.revision;
        let proof = match std::mem::take(&mut model.phase) {
            Phase::Passed(proof) | Phase::Checking(Some(proof)) => Some(proof),
            _ => None,
        };
        model.phase = Phase::Checking(proof);
        Some(Ticket {
            version: self.catalog.versions[&id],
            model: id,
            auth_recheck: model.auth_recheck,
            stamp: model.stamp,
        })
    }

    pub(super) fn checking(&self, ticket: &Ticket) -> bool {
        self.models.get(&ticket.model).is_some_and(|model| {
            model.stamp == ticket.stamp && matches!(model.phase, Phase::Checking(_))
        })
    }

    pub(super) fn retry_auth(
        &mut self,
        ticket: &Ticket,
        fault: Fault,
        at: Instant,
        auth_recheck: bool,
    ) {
        if let Some(model) = self.models.get_mut(&ticket.model).filter(|m| m.stamp == ticket.stamp) {
            self.revision += 1;
            model.stamp = self.revision;
            model.auth_recheck = auth_recheck;
            model.phase = Phase::Retry(fault, at);
        }
    }

    pub(super) fn mark_auth_recheck(&mut self, ticket: &Ticket) {
        if self.catalog.versions.get(&ticket.model) == Some(&ticket.version) {
            if let Some(model) = self.models.get_mut(&ticket.model) {
                model.auth_recheck = true;
            }
        }
    }

    pub(super) fn end(&mut self, ticket: &Ticket, result: Result<(), Fault>, now: Instant) {
        let Some(model) = self
            .models
            .get_mut(&ticket.model)
            .filter(|model| model.stamp == ticket.stamp && matches!(model.phase, Phase::Checking(_)))
        else {
            return;
        };
        self.revision += 1;
        model.stamp = self.revision;
        model.phase = match result {
            Ok(()) => {
                model.failures = 0;
                model.blocked = false;
                model.auth_recheck = false;
                Phase::Passed(Arc::new(Proof {
                    revision: model.stamp,
                    version: self.catalog.versions[&ticket.model],
                    revoked: AtomicBool::new(false),
                }))
            }
            Err(fault) if !model.blocked && transient(fault) => {
                let shift = model.failures.min(5);
                model.failures = (model.failures + 1).min(5);
                let delay = (1 << shift).min(30);
                let delay = match fault {
                    Fault::Rate(Some(retry)) | Fault::Quota(Some(retry)) => delay.max(retry),
                    _ => delay,
                };
                Phase::Retry(fault, now + Duration::from_secs(delay.min(86_400)))
            }
            Err(fault) => {
                model.blocked = true;
                model.auth_recheck = false;
                Phase::Refused(fault)
            }
        };
    }

    pub(super) fn allows_retry(&self, id: &str, proof: &Proof) -> bool {
        !proof.revoked()
            && self
                .catalog
                .versions
                .get(id)
                .is_none_or(|version| *version == proof.version)
            && self.models.get(id).is_none_or(|model| !model.blocked)
    }

    pub(super) fn revoke(&mut self, id: &str, identity: u64, proof: &Proof, fault: Fault) {
        // 旧尝试仍失去其重试凭据，但不得更改新账号或新目录代次的资格。
        proof.revoked.store(true, Relaxed);
        if self.identity != identity || self.catalog.versions.get(id) != Some(&proof.version) {
            return;
        }
        let Some(model) = self.models.get_mut(id) else {
            return;
        };
        let invalidate = match &model.phase {
            Phase::Passed(current) | Phase::Checking(Some(current)) => {
                current.revision == proof.revision
            }
            Phase::Checking(None) | Phase::Retry(..) => true,
            Phase::Pending | Phase::Refused(_) => false,
        };
        if invalidate {
            self.revision += 1;
            model.stamp = self.revision;
            model.blocked = true;
            model.auth_recheck = false;
            model.phase = Phase::Refused(fault);
        }
    }
}

impl Model {
    pub(super) fn proof(&self) -> Option<&Arc<Proof>> {
        match &self.phase {
            Phase::Passed(proof) | Phase::Checking(Some(proof)) => Some(proof),
            _ => None,
        }
    }

    pub(super) fn label(&self) -> String {
        match self.phase {
            Phase::Pending => "待验证".to_owned(),
            Phase::Checking(_) => "验证中".to_owned(),
            Phase::Passed(_) => "可用".to_owned(),
            Phase::Retry(fault, _) => format!("暂未通过：{}", fault.message()),
            Phase::Refused(fault) => format!("未通过：{}", fault.message()),
        }
    }
}

fn transient(fault: Fault) -> bool {
    matches!(
        fault,
        Fault::Gateway(_)
            | Fault::Timeout
            | Fault::Deadline
            | Fault::Broken
            | Fault::Rate(_)
            | Fault::Quota(_)
            | Fault::Offline
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sharing::Catalog;

    fn catalog(models: &[&str]) -> Arc<Catalog> {
        Arc::new(Catalog {
            serial: 1,
            models: models.iter().map(|id| (*id).into()).collect(),
            model: models[0].into(),
            versions: models
                .iter()
                .map(|id| ((*id).into(), Uuid::new_v4()))
                .collect(),
        })
    }

    #[test]
    fn slow_timeouts_do_not_starve_first_checks_or_other_due_retries() {
        let mut validation = Validation::default();
        validation.catalog(catalog(&["A", "B", "C", "D"]));
        let mut now = Instant::now();
        for expected in ["A", "B", "C", "D", "A", "B", "C", "A"] {
            assert_eq!(validation.next(now), Some(expected));
            let ticket = validation.begin(expected.into()).unwrap();
            now += Duration::from_secs(45);
            let result = if expected == "D" {
                Ok(())
            } else {
                Err(Fault::Timeout)
            };
            validation.end(&ticket, result, now);
        }
        assert!(validation.models["D"].proof().is_some());
    }

    #[test]
    fn revoke_during_checking_discards_late_success_and_stays_refused() {
        let mut validation = Validation::default();
        validation.catalog(catalog(&["A"]));
        let first = validation.begin("A".into()).unwrap();
        validation.end(&first, Ok(()), Instant::now());
        let proof = validation.models["A"].proof().unwrap().clone();
        let checking = validation.begin("A".into()).unwrap();
        assert_eq!(
            validation.models["A"].proof().unwrap().revision,
            proof.revision
        );
        assert_eq!(validation.models["A"].label(), "验证中");
        validation.revoke("A", validation.identity, &proof, Fault::Forbidden);
        assert!(!validation.checking(&checking));
        assert!(validation.models["A"].proof().is_none());
        assert!(validation.models["A"].blocked);
        assert!(!validation.allows_retry("A", &proof));
        validation.end(&checking, Ok(()), Instant::now());
        assert!(validation.models["A"].proof().is_none());
        validation.revoke("A", validation.identity, &proof, Fault::Forbidden);
    }

    #[test]
    fn revoke_before_revalidation_keeps_pending_state() {
        let mut validation = Validation::default();
        validation.catalog(catalog(&["A"]));
        let first = validation.begin("A".into()).unwrap();
        validation.end(&first, Ok(()), Instant::now());
        let proof = validation.models["A"].proof().unwrap().clone();
        validation.observe(Some("another refreshed credential"));
        validation.revoke("A", validation.identity, &proof, Fault::Forbidden);
        assert!(matches!(validation.models["A"].phase, Phase::Pending));
    }
}
