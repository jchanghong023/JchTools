//! 共享状态、退避序列与可中断等待 UT（迁移旧 backoff/stop 断言的纯逻辑部分）。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::git_tools::testing::{collect_logs, joined, logs_fn};
use std::sync::{atomic::Ordering, Mutex};
use std::time::Duration;

#[test]
fn backoff_follows_required_sequence() {
    // 旧集成测试断言：5→10→20→40→80→80…（含第 0 次按第 1 次计）。
    let unit = BACKOFF_UNIT;
    let wants = [5u64, 5, 10, 20, 40, 80, 80, 80];
    for (index, want) in wants.iter().enumerate() {
        let got = backoff_duration(u64::try_from(index).unwrap(), unit).as_secs();
        assert_eq!(got, *want, "attempt={index}");
    }
    assert_eq!(
        backoff_duration(3, Duration::from_millis(10)),
        Duration::from_millis(40)
    );
    assert_eq!(
        backoff_duration(99, Duration::from_secs(u64::MAX)),
        Duration::MAX
    );
}

#[test]
fn shared_defaults_and_setters() {
    let shared = GitShared::new();
    assert_eq!(shared.state(), "未开始");
    assert_eq!(shared.stage.lock().unwrap().as_str(), "扫描");
    assert_eq!(shared.total.load(Ordering::Relaxed), 0);
    shared.set_stage("push");
    shared.set_state("完成");
    shared.set_current("a.txt");
    assert_eq!(shared.stage.lock().unwrap().as_str(), "push");
    assert_eq!(shared.state(), "完成");
    assert_eq!(shared.current.lock().unwrap().as_str(), "a.txt");
    shared.set_failed();
    assert_eq!(shared.state(), "失败");
    assert_eq!(shared.stage.lock().unwrap().as_str(), "失败");
    GitShared::set_text(&shared.repo, "C:\\repo");
    assert_eq!(shared.repo.lock().unwrap().as_str(), "C:\\repo");
}

fn poisoned_mutex() -> Mutex<String> {
    let shared = std::sync::Arc::new(Mutex::new("x".to_owned()));
    let worker = std::thread::spawn({
        let shared = shared.clone();
        move || {
            let _guard = shared.lock().unwrap();
            panic!("poison");
        }
    });
    assert!(worker.join().is_err());
    std::sync::Arc::try_unwrap(shared).unwrap()
}

#[test]
fn poisoned_locks_fall_back_without_panicking() {
    let slot = poisoned_mutex();
    GitShared::set_text(&slot, "ignored");
    assert_eq!(slot.lock().unwrap_err().into_inner().as_str(), "x");

    let mut shared = GitShared::new();
    shared.state = poisoned_mutex();
    assert_eq!(shared.state(), "", "锁中毒时终态回落空串");
}

#[test]
fn cancellable_wait_honours_zero_cancel_and_completion() {
    let control = Control::default();
    let shared = GitShared::new();
    assert!(cancellable_wait(&control, Duration::ZERO, &shared));
    assert_eq!(shared.retry_wait.load(Ordering::Relaxed), 0);

    assert!(cancellable_wait(
        &control,
        Duration::from_millis(15),
        &shared
    ));
    assert_eq!(shared.retry_wait.load(Ordering::Relaxed), 0);

    control.cancel();
    assert!(!cancellable_wait(
        &control,
        Duration::from_secs(30),
        &shared
    ));
    assert_eq!(shared.retry_wait.load(Ordering::Relaxed), 0);
}

#[test]
fn wait_retry_updates_shared_and_logs_once() {
    let control = Control::default();
    let shared = GitShared::new();
    let logs = collect_logs();
    let log = logs_fn(&logs);
    let ctx = Ctx {
        branch: "main",
        push_url: crate::git_tools::testing::URL,
        control: &control,
        shared: &shared,
        log: &log,
        unit: Duration::from_millis(5),
    };
    let mut attempt = 0u64;
    assert!(ctx.wait_retry(&mut attempt));
    assert_eq!(attempt, 1);
    assert_eq!(shared.retry.load(Ordering::Relaxed), 1);
    assert_eq!(shared.stage.lock().unwrap().as_str(), "重试中");
    assert!(
        joined(&logs).contains("第 1 次失败：等待 0.0 秒后重试"),
        "{}",
        joined(&logs)
    );

    // 已取消：不递增、不等待。
    control.cancel();
    let mut attempt = 7u64;
    assert!(!ctx.wait_retry(&mut attempt));
    assert_eq!(attempt, 7);
}

#[test]
fn wait_retry_stops_when_log_callback_cancels() {
    let control = Control::default();
    let shared = GitShared::new();
    let log = |_line: &str| {
        control.cancel();
    };
    let ctx = Ctx {
        branch: "main",
        push_url: crate::git_tools::testing::URL,
        control: &control,
        shared: &shared,
        log: &log,
        unit: Duration::from_secs(30),
    };
    let mut attempt = 0u64;
    assert!(!ctx.wait_retry(&mut attempt));
    assert_eq!(attempt, 1);
    assert_eq!(shared.retry_wait.load(Ordering::Relaxed), 0);
}
