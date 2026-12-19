//! 串行所有权：定时调度循环处理固定刷新动作的附加、取消、认领及进程退出。
use crate::refresh_pipe::Pipe;
use crate::{
    refresh_pipe::Server,
    runner::{Execution, NativeProcess, Process},
    service::Worker,
    storage::{self, Start},
};
use std::fs::File;
use std::path::Path;

struct Active<P> {
    id: u64,
    execution: Execution<P>,
}

pub(crate) struct Refresh<P = NativeProcess, T = File> {
    pipe: Option<Server<T>>,
    next_id: u64,
    scheduled: Option<Active<P>>,
    standalone: Option<Active<P>>,
}

impl Refresh {
    pub(crate) fn new(root: &Path) -> Self {
        Self::with_server(Server::new(root))
    }

    #[cfg(test)]
    pub(crate) fn without_pipe_for_test() -> Self {
        Self {
            pipe: None,
            next_id: 0,
            scheduled: None,
            standalone: None,
        }
    }
}

impl<P: Process, T: Pipe> Refresh<P, T> {
    pub(crate) fn with_server(server: Result<Server<T>, String>) -> Self {
        let pipe = server
            .inspect_err(|_| {
                tracing::warn!(
                    event = "scheduled_refresh_ipc_failed",
                    category = "ipc",
                    "CodeAgent 刷新通道不可用"
                );
            })
            .ok();
        Self {
            pipe,
            next_id: 0,
            scheduled: None,
            standalone: None,
        }
    }

    fn next_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    pub(crate) fn poll(&mut self, workers: &mut Vec<Worker>, dispatch: bool) {
        if let Some(pipe) = self.pipe.as_mut() {
            pipe.poll();
            if !dispatch {
                pipe.reject_ready();
            }
        }
        if dispatch {
            self.join_existing();
        }
        let orphaned = self.standalone.as_ref().is_some_and(|active| {
            self.pipe
                .as_ref()
                .is_none_or(|pipe| !pipe.waiting(active.id))
        });
        poll_active(&mut self.standalone, self.pipe.as_mut(), orphaned, workers);
        poll_active(&mut self.scheduled, self.pipe.as_mut(), false, workers);
    }

    pub(crate) fn adopt_started_at(&mut self) -> Option<i64> {
        self.standalone.as_mut().and_then(|active| {
            active
                .execution
                .demand_active()
                .then_some(active.execution.started)
        })
    }

    pub(crate) fn start_scheduled(&mut self, start: Start, workers: &mut Vec<Worker>) {
        if start.adopted {
            // 同一循环内，认领时间只能来自尚未离开此槽位的执行。
            if let Some(mut active) = self.standalone.take() {
                active.execution.link(start);
                self.scheduled = Some(active);
            }
        } else {
            match Execution::scheduled(start) {
                Ok(execution) => {
                    self.scheduled = Some(Active {
                        id: self.next_id(),
                        execution,
                    });
                }
                Err(completed) => workers.push(Worker::save(completed)),
            }
        }
    }

    fn join_existing(&mut self) {
        let Some(pipe) = self.pipe.as_mut().filter(|pipe| pipe.ready()) else {
            return;
        };
        let existing = self
            .standalone
            .as_mut()
            .and_then(|active| active.execution.demand_active().then_some(active.id))
            .or_else(|| {
                self.scheduled.as_mut().and_then(|active| {
                    let task_id = active.execution.task_id()?;
                    (storage::still_merge_eligible(task_id).unwrap_or(false)
                        && active.execution.active().unwrap_or(false))
                    .then_some(active.id)
                })
            });
        if let Some(id) = existing {
            pipe.attach_ready(id);
        }
    }

    pub(crate) fn attach_waiters(&mut self) {
        self.join_existing();
        if !self.pipe.as_ref().is_some_and(Server::ready) {
            return;
        }
        // 此槽位可能在推进计划时刚结束，由下一次轮询先结算再启动。
        if self.standalone.is_some() {
            return;
        }
        let id = self.next_id();
        let Some(pipe) = self.pipe.as_mut() else {
            return;
        };
        pipe.attach_ready(id);
        if let Some(execution) = Execution::on_demand() {
            self.standalone = Some(Active { id, execution });
        } else {
            pipe.finish(id, false);
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.scheduled.is_some()
            || self.standalone.is_some()
            || self.pipe.as_ref().is_some_and(Server::ready)
    }

    pub(crate) fn append_active_labels(&self, labels: &mut Vec<String>) {
        if let Some(name) = self
            .scheduled
            .as_ref()
            .and_then(|active| active.execution.task_name())
        {
            labels.push(format!("定时任务：{name}"));
        }
        if self.standalone.is_some() {
            labels.push("CodeAgent 刷新".into());
        }
    }

    pub(crate) fn shutdown(mut self, workers: &mut Vec<Worker>) {
        drop(self.pipe.take());
        poll_active::<P, T>(&mut self.standalone, None, true, workers);
        poll_active::<P, T>(&mut self.scheduled, None, true, workers);
    }
}

fn poll_active<P: Process, T: Pipe>(
    slot: &mut Option<Active<P>>,
    pipe: Option<&mut Server<T>>,
    cancel: bool,
    workers: &mut Vec<Worker>,
) {
    let Some(outcome) = slot
        .as_mut()
        .and_then(|active| active.execution.poll(cancel))
    else {
        return;
    };
    if let Some(active) = slot.take() {
        let (ok, completion) = active.execution.finish(outcome);
        if let Some(pipe) = pipe {
            pipe.finish(active.id, ok);
        }
        if let Some(completion) = completion {
            workers.push(Worker::save(completion));
        }
    }
}

#[cfg(test)]
mod tests;
