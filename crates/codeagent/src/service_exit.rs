use jchtools_foundation::app_exit::Phase;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub(crate) enum Task {
    Credential,
    Center,
    Node,
    Settings,
}

const LABELS: [&str; 4] = [
    "CodeAgent 凭据维护",
    "模型共享中心请求",
    "模型共享节点执行或验证",
    "模型共享设置更新",
];

#[derive(Default)]
struct State {
    paused: bool,
    stopping: bool,
    active: [usize; LABELS.len()],
    refresh: Weak<OnceLock<bool>>,
}

#[derive(Clone, Default)]
pub(crate) struct Intake(Arc<Mutex<State>>);

impl Intake {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // 只有维护循环执行命令；恢复请求持有本轮结果，最后一位等待者退出即撤销纯按需请求。
    pub(crate) fn refresh(&self) -> Arc<OnceLock<bool>> {
        let mut state = self.lock();
        if let Some(active) = state.refresh.upgrade().filter(|r| r.get().is_none()) {
            return active;
        }
        let next = Arc::new(OnceLock::new());
        state.refresh = Arc::downgrade(&next);
        next
    }

    pub(crate) fn refresh_requested(&self) -> bool {
        self.lock().refresh.upgrade().is_some_and(|r| r.get().is_none())
    }

    pub(crate) fn start(&self, task: Task) -> Option<Work> {
        let mut state = self.lock();
        if state.paused {
            return None;
        }
        state.active[task as usize] += 1;
        Some(Work(self.clone(), task))
    }

    // 已受理请求可以收尾，包括认证恢复；其活动状态持续到恢复线程结束。
    pub(crate) fn continuation(&self, task: Task) -> Work {
        self.lock().active[task as usize] += 1;
        Work(self.clone(), task)
    }

    pub(crate) fn phase(&self, phase: Phase) -> Vec<String> {
        let mut state = self.lock();
        match phase {
            Phase::Prepare => {
                state.paused = true;
                return state
                    .active
                    .iter()
                    .zip(LABELS)
                    .filter(|(count, _)| **count != 0)
                    .map(|(_, label)| label.to_owned())
                    .collect();
            }
            Phase::Cancel => state.paused = state.stopping,
            Phase::Stop => {
                state.paused = true;
                state.stopping = true;
            }
        }
        Vec::new()
    }

    pub(crate) fn paused(&self) -> bool {
        self.lock().paused
    }

    pub(crate) fn stopping(&self) -> bool {
        self.lock().stopping
    }

    pub(crate) fn idle(&self) -> bool {
        self.lock().active.iter().all(|&count| count == 0)
    }
}

pub(crate) struct Work(Intake, Task);

impl Drop for Work {
    fn drop(&mut self) {
        self.0.lock().active[self.1 as usize] -= 1;
    }
}
