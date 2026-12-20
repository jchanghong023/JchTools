use super::super::super::xberg::{ensure_background_with, BackgroundChild, BackgroundHooks};
use super::super::{capture_logs, temp_dir};
use super::failure_parts;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io;
use std::os::windows::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

struct FakeChild {
    pid: u32,
    outcomes: VecDeque<io::Result<Option<ExitStatus>>>,
}

impl BackgroundChild for FakeChild {
    fn id(&self) -> u32 {
        self.pid
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.outcomes.pop_front().unwrap_or(Ok(None))
    }
}

struct LeaseFixture(PathBuf);

impl LeaseFixture {
    fn new() -> Self {
        Self(temp_dir("background-lease"))
    }

    fn open(&self) -> File {
        File::create(self.0.join("lease.lock")).expect("lease fixture")
    }
}

impl Drop for LeaseFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn clock(step: Duration) -> impl FnMut() -> Instant {
    let mut instant = Instant::now();
    move || {
        let now = instant;
        instant += step;
        now
    }
}

#[test]
fn an_existing_background_returns_a_lease_without_launching_a_worker() {
    let file = LeaseFixture::new();
    let lease = ensure_background_with(
        BackgroundHooks {
            exiting: &mut || Ok(false),
            resume: &mut || Ok(()),
            lease: &mut |_| Ok(file.open()),
            worker: &mut || panic!("existing background must not need a worker installation"),
            spawn: &mut |_| -> io::Result<FakeChild> {
                panic!("existing background must not spawn")
            },
        },
        Instant::now,
        &AtomicBool::new(false),
    )
    .expect("existing background lease");
    assert!(lease.is_some());
}

#[test]
fn an_active_exit_gate_or_a_failed_gate_query_prevents_background_start() {
    for (state, message) in [
        (Ok(true), "正在退出"),
        (
            Err("exit state unavailable".into()),
            "exit state unavailable",
        ),
    ] {
        let failure = ensure_background_with(
            BackgroundHooks {
                exiting: &mut || state.clone(),
                resume: &mut || panic!("do not resume while exiting or unable to check"),
                lease: &mut |_| panic!("do not take a lease"),
                worker: &mut || panic!("no worker needed"),
                spawn: &mut |_| -> io::Result<FakeChild> { panic!("no spawn") },
            },
            Instant::now,
            &AtomicBool::new(false),
        )
        .expect_err("exit check blocks OCR");
        assert_eq!((failure.code, failure.kind), (1, "runtime"));
        assert!(failure.message.contains(message), "{}", failure.message);
    }
}

#[test]
fn resume_error_prevents_opening_a_lease() {
    let failure = ensure_background_with(
        BackgroundHooks {
            exiting: &mut || Ok(false),
            resume: &mut || Err("resume failed".into()),
            lease: &mut |_| panic!("resume errors must not be ignored"),
            worker: &mut || panic!("no worker needed"),
            spawn: &mut |_| -> io::Result<FakeChild> { panic!("no spawn") },
        },
        Instant::now,
        &AtomicBool::new(false),
    )
    .expect_err("resume failure");
    assert_eq!((failure.code, failure.kind), (1, "runtime"));
    assert_eq!(failure.message, "resume failed");
}

#[test]
fn worker_installation_failure_is_an_xberg_failure_not_a_timeout() {
    let failure = ensure_background_with(
        BackgroundHooks {
            exiting: &mut || Ok(false),
            resume: &mut || Ok(()),
            lease: &mut |_| Err("not ready".into()),
            worker: &mut || Err("missing worker".into()),
            spawn: &mut |_| -> io::Result<FakeChild> { panic!("missing worker must not launch") },
        },
        Instant::now,
        &AtomicBool::new(false),
    )
    .expect_err("missing worker");
    assert_eq!((failure.code, failure.kind), (3, "xberg"));
    assert_eq!(failure.message, "missing worker");
}

#[test]
fn exit_after_the_initial_probe_prevents_worker_launch() {
    let mut events = [Ok(false), Ok(true)].into_iter();
    let failure = ensure_background_with(
        BackgroundHooks {
            exiting: &mut || events.next().expect("unexpected exit gate query"),
            resume: &mut || Ok(()),
            lease: &mut |_| Err("not ready".into()),
            worker: &mut || Ok(PathBuf::from("worker.exe")),
            spawn: &mut |_| -> io::Result<FakeChild> { panic!("exit begins before the launch") },
        },
        clock(Duration::from_secs(1)),
        &AtomicBool::new(false),
    )
    .expect_err("startup interrupted by exit");
    assert!(failure.message.contains("正在退出"), "{}", failure.message);
}

#[test]
fn launch_failure_returns_the_underlying_error_without_waiting_for_timeout() {
    let failure = ensure_background_with(
        BackgroundHooks {
            exiting: &mut || Ok(false),
            resume: &mut || Ok(()),
            lease: &mut |_| Err("not ready".into()),
            worker: &mut || Ok(PathBuf::from("missing-worker.exe")),
            spawn: &mut |_| -> io::Result<FakeChild> {
                Err(io::Error::new(io::ErrorKind::NotFound, "missing exe"))
            },
        },
        clock(Duration::from_secs(1)),
        &AtomicBool::new(false),
    )
    .expect_err("worker cannot launch");
    assert_eq!(
        failure_parts(&failure),
        (1, "runtime", "background_start", Some("spawn_failed"))
    );
    assert!(
        failure.message.contains("无法启动 OCR 后台") && failure.message.contains("missing exe"),
        "{}",
        failure.message
    );
}

#[test]
fn worker_exit_and_wait_failure_report_distinct_diagnostics() {
    let exit_status = ExitStatus::from_raw(7);
    for (outcome, reason, message) in [
        (
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "wait boom")),
            "wait_failed",
            "wait boom".to_owned(),
        ),
        (Ok(Some(exit_status)), "early_exit", exit_status.to_string()),
    ] {
        let mut outcomes = Some(outcome);
        let failure = ensure_background_with(
            BackgroundHooks {
                exiting: &mut || Ok(false),
                resume: &mut || Ok(()),
                lease: &mut |_| Err("not ready".into()),
                worker: &mut || Ok(PathBuf::from("worker.exe")),
                spawn: &mut |_| {
                    Ok(FakeChild {
                        pid: 742,
                        outcomes: [outcomes.take().expect("do not restart a failed child")].into(),
                    })
                },
            },
            clock(Duration::from_secs(1)),
            &AtomicBool::new(false),
        )
        .expect_err("worker failed before readiness");
        assert_eq!(
            failure_parts(&failure),
            (1, "runtime", "background_start", Some(reason))
        );
        assert!(failure.message.contains(&message), "{}", failure.message);
    }
}

#[test]
fn a_clean_exit_retries_startup_until_a_lease_is_held() {
    let file = LeaseFixture::new();
    let mut attempts = 0;
    let mut workers = [
        FakeChild {
            pid: 901,
            outcomes: [Ok(Some(ExitStatus::from_raw(0)))].into(),
        },
        FakeChild {
            pid: 902,
            outcomes: VecDeque::new(),
        },
    ]
    .into_iter();
    let (result, logs) = capture_logs(|| {
        ensure_background_with(
            BackgroundHooks {
                exiting: &mut || Ok(false),
                resume: &mut || Ok(()),
                lease: &mut |_| {
                    attempts += 1;
                    if attempts == 3 {
                        Ok(file.open())
                    } else {
                        Err("not ready".into())
                    }
                },
                worker: &mut || Ok(PathBuf::from("worker.exe")),
                spawn: &mut |_| Ok(workers.next().expect("unexpected worker launch")),
            },
            clock(Duration::from_secs(1)),
            &AtomicBool::new(false),
        )
    });
    assert!(result.expect("lease returned").is_some());
    assert!(
        logs.contains("peer_pid=901") && logs.contains("peer_pid=902"),
        "{logs}"
    );
}

#[test]
fn cancellation_during_startup_probe_prevents_launch() {
    let cancelled = AtomicBool::new(false);
    let failure = ensure_background_with(
        BackgroundHooks {
            exiting: &mut || Ok(false),
            resume: &mut || Ok(()),
            lease: &mut |_| {
                cancelled.store(true, Ordering::Release);
                Err("lease interrupted".into())
            },
            worker: &mut || panic!("must not locate the executable after cancellation"),
            spawn: &mut |_| -> io::Result<FakeChild> { panic!("must not launch") },
        },
        Instant::now,
        &cancelled,
    )
    .expect_err("cancelled startup");
    assert_eq!(
        failure_parts(&failure),
        (1, "runtime", "background_start", Some("cancelled"))
    );
}

#[test]
fn cancellation_wins_over_a_lease_that_arrived_during_startup() {
    let file = LeaseFixture::new();
    let cancelled = AtomicBool::new(false);
    let mut probes = 0;
    let mut launches = 0;
    let failure = ensure_background_with(
        BackgroundHooks {
            exiting: &mut || Ok(false),
            resume: &mut || Ok(()),
            lease: &mut |_| {
                probes += 1;
                if probes == 1 {
                    Err("not ready".into())
                } else {
                    cancelled.store(true, Ordering::Release);
                    Ok(file.open())
                }
            },
            worker: &mut || Ok(PathBuf::from("worker.exe")),
            spawn: &mut |_| {
                launches += 1;
                Ok(FakeChild {
                    pid: 413,
                    outcomes: VecDeque::new(),
                })
            },
        },
        Instant::now,
        &cancelled,
    )
    .expect_err("late lease must not proceed to inference");
    assert_eq!(
        failure_parts(&failure),
        (1, "runtime", "background_start", Some("cancelled"))
    );
    assert_eq!((probes, launches), (2, 1));
}

#[test]
fn waiting_for_a_running_worker_times_out_without_restarting_it() {
    let mut timeouts = Vec::new();
    let mut launches = 0;
    let failure = ensure_background_with(
        BackgroundHooks {
            exiting: &mut || Ok(false),
            resume: &mut || Ok(()),
            lease: &mut |timeout| {
                timeouts.push(timeout);
                Err("not ready".into())
            },
            worker: &mut || Ok(PathBuf::from("worker.exe")),
            spawn: &mut |_| {
                launches += 1;
                Ok(FakeChild {
                    pid: 43,
                    outcomes: VecDeque::new(),
                })
            },
        },
        clock(Duration::from_secs(4)),
        &AtomicBool::new(false),
    )
    .expect_err("startup deadline");
    assert_eq!(
        failure_parts(&failure),
        (1, "runtime", "background_start", Some("readiness_timeout"))
    );
    assert!(failure.message.contains("启动超时"), "{}", failure.message);
    assert_eq!(launches, 1);
    assert_eq!(
        timeouts,
        [
            Duration::from_millis(100),
            Duration::from_millis(250),
            Duration::from_millis(250)
        ]
    );
}
