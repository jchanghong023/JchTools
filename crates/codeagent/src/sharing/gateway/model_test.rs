//! CS-20：每轮独立持有固定数量的工作线程和有界快照，无后台历史或事件积压。
pub(super) mod client;
#[cfg(test)]
mod tests;

use super::Fault;
use client::{ErrorCode, Failure, Outcome, Request};
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, MutexGuard,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 只预览一条正在输出的请求。长文本分批丢弃前缀，不写入结果日志。
#[derive(Default, Clone)]
pub struct Preview {
    pub id: u64,
    pub thinking: String,
    pub answer: String,
    pub ended: bool,
}

impl Preview {
    fn append(text: &mut String, chunk: &str) {
        const LIMIT: usize = 8192;
        if chunk.len() >= LIMIT {
            text.clear();
            text.push_str(&chunk[chunk.ceil_char_boundary(chunk.len() - LIMIT)..]);
            return;
        }
        if text.len() + chunk.len() > LIMIT {
            let trim = text.len() - (LIMIT - chunk.len()).min(LIMIT / 2);
            text.drain(..text.ceil_char_boundary(trim));
        }
        text.push_str(chunk);
    }

    fn update(&mut self, id: u64, thinking: &str, answer: &str) {
        if self.id != id {
            if self.id != 0 && !self.ended {
                return;
            }
            self.id = id;
            self.ended = false;
            self.thinking.clear();
            self.answer.clear();
        }
        Self::append(&mut self.thinking, thinking);
        Self::append(&mut self.answer, answer);
    }
}

#[derive(Default, Clone)]
pub struct Snapshot {
    pub total: u64,
    pub success: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub target: u32,
    pub elapsed: Duration,
    pub success_time: Duration,
    pub lines: VecDeque<String>,
    pub preview: Preview,
    pub error: &'static str,
    retry_after: Option<(Instant, Duration)>,
}

impl Snapshot {
    pub fn in_flight(&self) -> u64 {
        self.total - self.success - self.failed - self.cancelled
    }
    pub fn rate(&self) -> String {
        let completed = u128::from(self.success + self.failed);
        if completed == 0 {
            return "—".into();
        }
        let rate = (u128::from(self.success) * 10_000 + completed / 2) / completed;
        format!("{}.{:02}%", rate / 100, rate % 100)
    }
    pub fn average(&self) -> String {
        if self.success == 0 {
            return "—".into();
        }
        let ms = self.success_time.as_millis() / u128::from(self.success);
        format!("{}.{:03} 秒", ms / 1000, ms % 1000)
    }
    fn retry_left(&self, now: Instant) -> Duration {
        self.retry_after.map_or(Duration::ZERO, |(since, wait)| {
            wait.saturating_sub(now.saturating_duration_since(since))
        })
    }

    #[cfg(test)]
    fn record(&mut self, id: u64, duration: Duration, result: &Outcome) -> Option<Duration> {
        self.record_at(id, Instant::now(), duration, result)
    }

    fn record_at(&mut self, id: u64, now: Instant, duration: Duration, result: &Outcome) -> Option<Duration> {
        const MISSING_MODEL: &str = "所选模型不存在，请检查模型共享设置";
        if self.preview.id == id {
            self.preview.ended = true;
        }
        let (detail, wait) = match result {
            Ok(sample) => {
                self.success += 1;
                self.success_time += duration;
                let speed = sample
                    .output
                    .filter(|&n| n > 0 && !sample.generation.is_zero())
                    .map_or_else(
                        || "—".to_owned(),
                        |n| {
                            let tenths =
                                u128::from(n) * 10_000_000_000 / sample.generation.as_nanos();
                            format!("{}.{:01} token/s", tenths / 10, tenths % 10)
                        },
                    );
                (
                    format!(
                        "成功    首 Token {:.2}s    生成速度 {speed}",
                        sample.first.as_secs_f64()
                    ),
                    None,
                )
            }
            Err(Failure::Stream(Fault::Cancelled)) => {
                self.cancelled += 1;
                ("取消".to_owned(), None)
            }
            Err(Failure::Http(code, after, category)) => {
                self.failed += 1;
                let reason = match (code, category) {
                    (401, _) => "请检查公司账号格式",
                    (403, _) => "请检查白名单或模型权限",
                    (404, ErrorCode::ModelNotFound) => MISSING_MODEL,
                    (404, ErrorCode::UpstreamNotFound) => "上游服务资源未找到",
                    (429, _) => "请求受限",
                    (503, _) => "服务暂不可用",
                    (504, _) => "请求超时",
                    _ => "请求失败",
                };
                if matches!(code, 401 | 403) || (*code == 404 && *category == ErrorCode::ModelNotFound) {
                    self.error = reason;
                }
                let minimum = Duration::from_secs(after.unwrap_or(0));
                if *code == 429 && *category == ErrorCode::GlobalRateLimit && minimum > self.retry_left(now) {
                    self.retry_after = Some((now, minimum));
                }
                (format!("失败    HTTP {code}  {reason}"), Some(minimum))
            }
            Err(Failure::Stream(fault)) => {
                self.failed += 1;
                let reason = if *fault == Fault::UnknownModel {
                    self.error = MISSING_MODEL;
                    MISSING_MODEL
                } else {
                    fault.message()
                };
                (format!("失败    {reason}"), Some(Duration::ZERO))
            }
        };
        let question = if id % 2 == 1 { 'A' } else { 'B' };
        let stamp = chrono::Local::now().format("%H:%M:%S").to_string();
        if self.lines.len() >= 50 {
            self.lines.pop_back();
        }
        self.lines.push_front(format!(
            "{stamp}    #{id:04}  {question}    {:.2}s    {detail}",
            duration.as_secs_f64()
        ));
        wait
    }
}

struct Round {
    start: Instant,
    stats: Mutex<Snapshot>,
    stopped: AtomicBool,
    wake: Condvar,
    request: Request,
}

impl Round {
    fn stats(&self) -> MutexGuard<'_, Snapshot> {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    fn stop(&self, stats: &mut Snapshot) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            stats.elapsed = self.start.elapsed();
            self.wake.notify_all();
        }
    }
    fn work(&self) {
        let mut delay = Duration::from_secs(1);
        loop {
            let id = {
                let mut stats = self.stats();
                loop {
                    if self.stopped() {
                        return;
                    }
                    let remaining = stats.retry_left(Instant::now());
                    if remaining.is_zero() {
                        stats.total += 1;
                        break stats.total;
                    }
                    stats = self.wait(stats, remaining);
                }
            };
            let started = Instant::now();
            let result = self.request.run(
                usize::from(id % 2 == 0),
                started,
                &|| self.stopped(),
                |thinking, answer| self.stats().preview.update(id, thinking, answer),
            );
            let ended = Instant::now();
            let mut stats = self.stats();
            let wait = stats.record_at(id, ended, ended.saturating_duration_since(started), &result);
            if !stats.error.is_empty() {
                self.stop(&mut stats);
            }
            if self.stopped() {
                return;
            }
            if let Some(minimum) = wait {
                let backoff = delay.max(minimum);
                delay = (delay * 2).min(Duration::from_secs(30));
                while !self.stopped() {
                    let left = backoff.saturating_sub(ended.elapsed());
                    if left.is_zero() {
                        break;
                    }
                    stats = self.wait(stats, left);
                }
            } else {
                delay = Duration::from_secs(1);
            }
        }
    }

    fn wait<'a>(&self, stats: MutexGuard<'a, Snapshot>, remaining: Duration) -> MutexGuard<'a, Snapshot> {
        // 长 Retry-After 分段等待，避免超大时间值溢出，停止时立即唤醒。
        self.wake
            .wait_timeout_while(stats, remaining.min(Duration::from_secs(3600)), |_| !self.stopped())
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }
}

pub struct Run {
    round: Arc<Round>,
    workers: Vec<JoinHandle<()>>,
}

impl Run {
    pub fn start(parallel: &str, account: &str, model: &str) -> Result<Self, String> {
        let target = parallel
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=32).contains(n))
            .ok_or("并行请求数请输入 1～32 的整数。")?;
        let account = account.trim();
        if !crate::sharing::allowlist::valid(account) {
            return Err("请输入白名单中的公司账号（字母、数字或下划线）。".into());
        }
        if model.trim().is_empty() {
            return Err("请先在模型共享中选择模型。".into());
        }
        Self::launch(
            target,
            Request::new(account, model, crate::sharing::settings::target()),
        )
    }

    fn launch(target: u32, request: Request) -> Result<Self, String> {
        let round = Arc::new(Round {
            start: Instant::now(),
            stats: Mutex::new(Snapshot {
                target,
                ..Snapshot::default()
            }),
            stopped: AtomicBool::new(false),
            wake: Condvar::new(),
            request,
        });
        let mut workers = Vec::new();
        // 所有槽位就绪后再放行，启动失败不发起部分请求。
        let mut stats = round.stats();
        for _ in 0..target {
            let worker = round.clone();
            let Ok(handle) = thread::Builder::new().spawn(move || worker.work()) else {
                round.stop(&mut stats);
                return Err("无法启动测试线程，请降低并行请求数。".into());
            };
            workers.push(handle);
        }
        drop(stats);
        Ok(Self { round, workers })
    }

    pub fn stop(&self) {
        self.round.stop(&mut self.round.stats());
    }
    pub fn stopping(&self) -> bool {
        self.round.stopped()
    }
    pub fn finished(&self) -> bool {
        self.workers.iter().all(JoinHandle::is_finished)
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut stats = self.round.stats();
        if !self.stopping() {
            stats.elapsed = self.round.start.elapsed();
        }
        stats.clone()
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        self.stop();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}
