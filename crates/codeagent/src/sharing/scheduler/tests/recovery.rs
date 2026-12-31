#![allow(clippy::unwrap_used)]

use super::*;
use crate::service_exit::Intake;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

const PROBE_TIMEOUT_MS: u64 = 10_000;

fn is_probe(job: &Job) -> bool {
    job.body
        .get("max_tokens")
        .and_then(Value::as_u64)
        .is_some_and(|value| value == 16)
}

fn assert_probe(job: &Job, model: &str) {
    assert!(!job.retry);
    assert_eq!(job.remaining_ms, PROBE_TIMEOUT_MS);
    assert_eq!(job.day, DAY);
    assert_eq!(
        job.body,
        json!({
            "model": model,
            "stream": true,
            "messages": [{"role": "user", "content": "请回复 OK。"}],
            "max_tokens": 16,
            "thinking": {"type": "disabled"},
        })
    );
}

pub(super) fn probe_answer() -> Event {
    Event::Chunk(json!({"choices":[{"index":0,"delta":{"content":"OK"},"finish_reason":"stop"}]}))
}

fn probe_ok(job: &Job, model: &str, emit: &mut Emit<'_>, total: u64) {
    assert_probe(job, model);
    start(emit);
    assert!(emit(probe_answer()));
    assert!(emit(Event::Usage(tokens(total))));
    finish(emit, None);
}

fn probe_fail(job: &Job, model: &str, emit: &mut Emit<'_>) {
    assert_probe(job, model);
    start(emit);
    assert!(emit(Event::Usage(tokens(2))));
    finish(emit, Some(Fault::Broken));
}

fn stop_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

fn recover(pool: &Arc<Pool>, stop: &Arc<AtomicBool>) -> usize {
    let handles = pool.recover_due(stop, &Intake::default());
    let count = handles.len();
    for handle in handles {
        handle.join().unwrap();
    }
    count
}

fn advance_with(f: &Fixture, generation: Uuid, node: &Advert, seconds: u64) {
    let mut left = seconds;
    while left != 0 {
        let step = left.min(10);
        f.clock.seconds.fetch_add(step, Ordering::Relaxed);
        assert!(f.pool.heartbeat(generation, node.clone()));
        left -= step;
    }
}

fn advance_both(f: &Fixture, a: Uuid, b: Uuid, seconds: u64) {
    let mut left = seconds;
    while left != 0 {
        let step = left.min(10);
        f.clock.seconds.fetch_add(step, Ordering::Relaxed);
        assert!(f.pool.heartbeat(a, advert(A, 2)));
        assert!(f.pool.heartbeat(b, advert(B, 2)));
        left -= step;
    }
}

#[test]
fn internal_probe_rejection_or_truncation_keeps_customer_requests_unavailable() {
    for fault in [
        Some(Fault::Invalid),
        Some(Fault::TooLarge(crate::sharing::InputLimit::Unknown)),
        None,
    ] {
        let f = Fixture::new();
        let generation = f.register(
            advert(A, 1),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                start(emit);
                if is_probe(&job) {
                    if fault.is_none() {
                        assert!(emit(Event::Chunk(json!({"choices":[{"index":0,"delta":{"content":"O"},"finish_reason":"length"}]}))));
                    }
                    finish(emit, fault);
                } else {
                    finish(emit, Some(Fault::Broken));
                }
                Ok(())
            },
        );
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
        advance_with(&f, generation, &advert(A, 1), 5);
        assert_eq!(recover(&f.pool, &stop_flag()), 1);
        assert_eq!(f.pool.cooldown(A), 10);
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    }
}

fn failing_node() -> (Fixture, Uuid, Arc<AtomicU64>) {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let generation = f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            observed.fetch_add(1, Ordering::Relaxed);
            if is_probe(&job) {
                probe_ok(&job, MODEL, emit, 5);
            } else {
                finish(emit, Some(Fault::Broken));
            }
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    assert_eq!(f.pool.cooldown(A), 5);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    (f, generation, calls)
}

#[test]
fn reconnected_node_waits_for_registration_before_recovery() {
    let (f, old, _) = failing_node();
    f.pool.disconnect(A, old);
    let db = rusqlite::Connection::open(f._root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_node BEFORE INSERT ON nodes BEGIN SELECT RAISE(ABORT,'fixture'); END;",
    )
    .unwrap();
    let current = f.register(
        advert(A, 2),
        |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            probe_ok(&job, MODEL, emit, 3);
            Ok(())
        },
    );
    let stop = stop_flag();
    advance_with(&f, current, &advert(A, 2), 10);
    assert_eq!(recover(&f.pool, &stop), 0);
    db.execute_batch("DROP TRIGGER reject_node").unwrap();
    advance_with(&f, current, &advert(A, 2), 10);
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(f.pool.available(MODEL), 1);
}

// CS-07：临时故障在冷却到期后由中心主动探测；业务请求不再充当试探，
// 有效非空回答恢复全部并发，探测保留节点用量但不计入客户请求或性能样本。
#[test]
fn active_probe_recovers_temporary_fault_without_business_traffic() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    f.register(
        advert(A, 3),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            let call = observed.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                finish(emit, Some(Fault::Broken));
            } else if is_probe(&job) {
                probe_ok(&job, MODEL, emit, 20);
            } else {
                start(emit);
                assert!(emit(chunk("answer")));
                finish(emit, None);
            }
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(f.pool.cooldown(A), 5);
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.rows().1[0].state, "冷却中");

    let stop = stop_flag();
    f.clock.seconds.store(5, Ordering::Relaxed);
    assert_eq!(f.pool.available(MODEL), 0);
    assert!(f.dispatch(false, 300, &mut |_| true).is_err());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(f.pool.cooldown(A), 0);
    assert_eq!(f.pool.rows().1[0].state, "等待恢复试探");

    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.cooldown(A), 0);
    assert_eq!(f.pool.rows().1[0].state, "就绪");
    let (summary, _) = f.pool.rows();
    assert!(summary.starts_with("在线 1｜可用 1｜请求 2｜分发 1"));
    assert!(summary.ends_with("原机重试 0｜换机 0｜成功 0"));
    assert_eq!(f.pool.rows().1[0].metrics[0].success, "—");
    let snapshot = f.pool.ledger.snapshot(DAY).unwrap();
    let all = &snapshot.ranges[2];
    assert_eq!(all.missing, 0);
    assert!(all.employees.is_empty());
    assert_eq!(all.nodes[0].tokens, Totals::default());
    let db = rusqlite::Connection::open(f._root.path().join("sharing-usage.sqlite3")).unwrap();
    let recorded = db
        .query_row("SELECT total FROM probe_usage", [], |row| row.get::<_, u64>(0))
        .unwrap();
    assert_eq!(recorded, 20);

    let slots = (0..3)
        .map(|_| {
            f.pool
                .reserve(&BTreeSet::from([A]), MODEL, MODEL_VERSION, false)
                .unwrap()
        })
        .collect::<Vec<_>>();
    drop(slots);
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    assert_eq!(calls.load(Ordering::Relaxed), 3);
}

// CS-07：探测连续失败按 5、10、20、30、60 秒退避并封顶；成功清零。
#[test]
fn probe_failures_back_off_cap_and_reset() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let fail_probe = Arc::new(AtomicBool::new(true));
    let fail_business = Arc::new(AtomicBool::new(true));
    let observed = Arc::clone(&calls);
    let probe_fail_flag = Arc::clone(&fail_probe);
    let business_fail_flag = Arc::clone(&fail_business);
    let generation = f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            observed.fetch_add(1, Ordering::Relaxed);
            if is_probe(&job) {
                assert_probe(&job, MODEL);
                start(emit);
                if probe_fail_flag.load(Ordering::Relaxed) {
                    assert!(emit(Event::Usage(tokens(2))));
                    finish(emit, Some(Fault::Broken));
                } else {
                    assert!(emit(probe_answer()));
                    assert!(emit(Event::Usage(tokens(2))));
                    finish(emit, None);
                }
            } else {
                if business_fail_flag.load(Ordering::Relaxed) {
                    finish(emit, Some(Fault::Broken));
                } else {
                    start(emit);
                    finish(emit, None);
                }
            }
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    assert_eq!(f.pool.cooldown(A), 5);
    let stop = stop_flag();

    // 首次到期扫描即使已经到期，也会消耗本轮的“全池加速”名额。
    advance_with(&f, generation, &advert(A, 2), 5);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.cooldown(A), 10);

    // 同一轮失去服务不得再次把等待缩到 1 秒。
    advance_with(&f, generation, &advert(A, 2), 2);
    assert_eq!(f.pool.cooldown(A), 8);
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.cooldown(A), 8);

    for (wait, expected, calls_after) in [(8, 20, 3), (20, 30, 4), (30, 60, 5), (60, 60, 6)] {
        advance_with(&f, generation, &advert(A, 2), wait);
        assert_eq!(recover(&f.pool, &stop), 1);
        assert_eq!(f.pool.cooldown(A), expected);
        assert_eq!(calls.load(Ordering::Relaxed), calls_after);
    }

    fail_probe.store(false, Ordering::Relaxed);
    advance_with(&f, generation, &advert(A, 2), 60);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 7);
    assert_eq!(f.pool.cooldown(A), 0);
    assert_eq!(f.pool.available(MODEL), 1);

    // 成功清零退避：下一次临时故障重新从 5 秒开始。
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    assert_eq!(f.pool.cooldown(A), 5);
}

// CS-07：空回答、空白回答或中断的探测都不放行，且计入下一轮退避。
#[test]
fn empty_or_interrupted_probe_never_restores() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let generation = f.register(
        advert(A, 1),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            let call = observed.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                finish(emit, Some(Fault::Broken));
                return Ok(());
            }
            assert_probe(&job, MODEL);
            match call {
                1 => {
                    start(emit);
                    finish(emit, None);
                }
                2 => {
                    start(emit);
                    assert!(emit(chunk("")));
                    finish(emit, None);
                }
                3 => {
                    start(emit);
                    assert!(emit(chunk("O")));
                    finish(emit, Some(Fault::Broken));
                }
                _ => {
                    start(emit);
                    assert!(emit(probe_answer()));
                    finish(emit, None);
                }
            }
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    let stop = stop_flag();
    for (wait, expected, calls_after) in [(5, 10, 2), (10, 20, 3), (20, 30, 4)] {
        advance_with(&f, generation, &advert(A, 1), wait);
        assert_eq!(recover(&f.pool, &stop), 1);
        assert_eq!(calls.load(Ordering::Relaxed), calls_after);
        assert_eq!(f.pool.available(MODEL), 0);
        assert_eq!(f.pool.cooldown(A), expected);
    }
    advance_with(&f, generation, &advert(A, 1), 30);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.cooldown(A), 0);
}

#[test]
fn consecutive_probe_timeouts_extend_budget_until_other_failure_or_success() {
    let f = Fixture::new();
    let clock = Arc::clone(&f.clock);
    let calls = AtomicU64::new(0);
    let generation = f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            if !is_probe(&job) {
                finish(emit, Some(Fault::Timeout));
                return Ok(());
            }
            let probe = calls.fetch_add(1, Ordering::Relaxed);
            let expected = if matches!(probe, 2 | 3 | 6) {
                30_000
            } else {
                10_000
            };
            assert_eq!(job.remaining_ms, expected);
            start(emit);
            match probe {
                0 => {
                    clock.seconds.fetch_add(10, Ordering::Relaxed);
                    assert!(!emit(chunk("迟到")));
                }
                3 => finish(emit, Some(Fault::Broken)),
                6 => {
                    clock.seconds.fetch_add(11, Ordering::Relaxed);
                    assert!(emit(probe_answer()));
                    finish(emit, None);
                }
                _ => finish(emit, Some(Fault::Timeout)),
            }
            Ok(())
        },
    );
    let stop = stop_flag();
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Timeout));
    for wait in [5, 10, 20, 30, 60, 60, 60] {
        assert_eq!(f.pool.cooldown(A), wait);
        advance_with(&f, generation, &advert(A, 2), wait);
        assert_eq!(f.pool.available(MODEL), 0);
        assert_eq!(recover(&f.pool, &stop), 1);
    }
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Timeout));
    advance_with(&f, generation, &advert(A, 2), 5);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(f.pool.cooldown(A), 10);
}

// CS-07：首轮探测恰好 10 秒即超时；停止中心取消在途探测并回收线程。
#[test]
fn probe_timeout_is_ten_seconds_and_stop_cancels_inflight() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let clock = Arc::clone(&f.clock);
    let generation = f.register(
        advert(A, 1),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            let call = observed.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                finish(emit, Some(Fault::Broken));
                return Ok(());
            }
            assert_probe(&job, MODEL);
            start(emit);
            clock.seconds.fetch_add(10, Ordering::Relaxed);
            assert!(!emit(chunk("late answer")));
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    let stop = stop_flag();
    advance_with(&f, generation, &advert(A, 1), 5);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.cooldown(A), 10);

    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Mutex::new(release_rx);
    let generation = f.register(
        advert(A, 1),
        move |job: Job, emit: &mut Emit<'_>, cancel: &Cancel<'_>| {
            let call = observed.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                finish(emit, Some(Fault::Broken));
                return Ok(());
            }
            if call == 1 {
                assert_probe(&job, MODEL);
                start(emit);
                entered_tx.send(()).unwrap();
                recv(&release_rx.lock().unwrap());
                assert!(cancel());
                return Err(Fault::Cancelled);
            }
            probe_ok(&job, MODEL, emit, 3);
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    advance_with(&f, generation, &advert(A, 1), 5);
    let stop = stop_flag();
    let handles = f.pool.recover_due(&stop, &Intake::default());
    assert_eq!(handles.len(), 1);
    recv(&entered_rx);
    assert_eq!(f.pool.rows().1[0].state, "恢复试探中");
    assert!(f.pool.recover_due(&stop, &Intake::default()).is_empty());
    stop.store(true, Ordering::Relaxed);
    assert!(f.pool.recover_due(&stop, &Intake::default()).is_empty());
    release_tx.send(()).unwrap();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.rows().1[0].state, "等待恢复试探");

    let stop = stop_flag();
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.cooldown(A), 0);
}

// CS-07：长流在途占用一路时，主动探测仍可在剩余并发上完成并立即放行其余容量。
#[test]
fn probe_recovers_remaining_capacity_while_long_stream_is_inflight() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Mutex::new(release_rx);
    let generation = f.register(
        advert(A, 3),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            match observed.fetch_add(1, Ordering::Relaxed) {
                0 => {
                    start(emit);
                    entered_tx.send(()).unwrap();
                    recv(&release_rx.lock().unwrap());
                    finish(emit, None);
                }
                1 => finish(emit, Some(Fault::Broken)),
                2 => probe_ok(&job, MODEL, emit, 5),
                _ => {
                    start(emit);
                    assert!(emit(chunk("short")));
                    finish(emit, None);
                }
            }
            Ok(())
        },
    );
    let pool = Arc::clone(&f.pool);
    let long = thread::spawn(move || dispatch(&pool, true, 300, &mut |_| true));
    recv(&entered_rx);
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.cooldown(A), 5);

    advance_with(&f, generation, &advert(A, 3), 5);
    let stop = stop_flag();
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.cooldown(A), 0);

    // 长流仍占一路，剩余两路立即可用，第四路仍受单节点并发限制。
    let first = f
        .pool
        .reserve(&BTreeSet::from([A]), MODEL, MODEL_VERSION, false)
        .unwrap();
    let second = f
        .pool
        .reserve(&BTreeSet::from([A]), MODEL, MODEL_VERSION, false)
        .unwrap();
    assert!(f
        .pool
        .reserve(&BTreeSet::from([A]), MODEL, MODEL_VERSION, false)
        .is_err());
    drop(first);
    drop(second);

    let mut forwarded = Vec::new();
    assert_eq!(
        f.dispatch(true, 300, &mut |value| {
            forwarded.push(value);
            true
        }),
        Ok(())
    );
    assert_eq!(forwarded[0]["choices"][0]["delta"]["content"], "short");
    release_tx.send(()).unwrap();
    assert_eq!(long.join().unwrap(), Ok(()));
    assert_eq!(f.pool.cooldown(A), 0);
    assert_eq!(calls.load(Ordering::Relaxed), 4);
}

// CS-07：同一故障轮次内多个在途调用同时失败只累计一次退避。
#[test]
fn concurrent_failures_in_one_round_count_once() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Mutex::new(release_rx);
    let generation = f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            observed.fetch_add(1, Ordering::Relaxed);
            if is_probe(&job) {
                probe_fail(&job, MODEL, emit);
                return Ok(());
            }
            start(emit);
            entered_tx.send(()).unwrap();
            recv(&release_rx.lock().unwrap());
            finish(emit, Some(Fault::Broken));
            Ok(())
        },
    );
    let pool = Arc::clone(&f.pool);
    let first = thread::spawn(move || dispatch(&pool, true, 300, &mut |_| true));
    let pool = Arc::clone(&f.pool);
    let second = thread::spawn(move || dispatch(&pool, true, 300, &mut |_| true));
    recv(&entered_rx);
    recv(&entered_rx);
    release_tx.send(()).unwrap();
    release_tx.send(()).unwrap();
    assert_eq!(first.join().unwrap(), Err(Fault::Broken));
    assert_eq!(second.join().unwrap(), Err(Fault::Broken));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.cooldown(A), 5);

    advance_with(&f, generation, &advert(A, 2), 5);
    let stop = stop_flag();
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(f.pool.cooldown(A), 10);
}

// CS-07：各节点恢复试探互不阻塞；同一节点只允许一路；探测期间业务不落到该节点。
#[test]
fn recovery_probes_run_parallel_one_per_node() {
    let f = Fixture::new();
    let probes = Arc::new(AtomicU64::new(0));
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let mut nodes = Vec::new();
    for id in [A, B] {
        let probes = Arc::clone(&probes);
        let entered_tx = entered_tx.clone();
        let release_rx = Arc::clone(&release_rx);
        let generation = f.register(
            advert(id, 2),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                if is_probe(&job) {
                    assert_probe(&job, MODEL);
                    probes.fetch_add(1, Ordering::Relaxed);
                    start(emit);
                    entered_tx.send(id).unwrap();
                    recv(&release_rx.lock().unwrap());
                    assert!(emit(probe_answer()));
                    assert!(emit(Event::Usage(tokens(5))));
                    finish(emit, None);
                } else {
                    finish(emit, Some(Fault::Broken));
                }
                Ok(())
            },
        );
        nodes.push((id, generation));
    }
    assert!(f.dispatch(false, 300, &mut |_| true).is_err());
    assert_eq!(probes.load(Ordering::Relaxed), 0);
    assert_eq!(nodes.len(), 2);
    for (id, _) in &nodes {
        assert_eq!(f.pool.cooldown(*id), 5);
    }
    f.clock.seconds.store(5, Ordering::Relaxed);
    for (id, generation) in &nodes {
        assert!(f.pool.heartbeat(*generation, advert(*id, 2)));
    }
    let stop = stop_flag();
    let handles = f.pool.recover_due(&stop, &Intake::default());
    assert_eq!(handles.len(), 2);
    let mut entered = vec![recv(&entered_rx), recv(&entered_rx)];
    entered.sort_unstable();
    assert_eq!(entered, [A, B]);
    assert_eq!(probes.load(Ordering::Relaxed), 2);
    assert!(f.pool.recover_due(&stop, &Intake::default()).is_empty());
    let (_, rows) = f.pool.rows();
    assert!(rows.iter().all(|row| row.state == "恢复试探中"));
    assert_eq!(f.pool.available(MODEL), 0);
    assert!(f.dispatch(false, 300, &mut |_| true).is_err());
    assert_eq!(probes.load(Ordering::Relaxed), 2);
    release_tx.send(()).unwrap();
    release_tx.send(()).unwrap();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(f.pool.available(MODEL), 2);
    for id in [A, B] {
        assert_eq!(f.pool.cooldown(id), 0);
    }
}

// CS-07：探测优先使用故障模型；原模型资格被撤销后改用仍有效的授权。
#[test]
fn recovery_prefers_failed_model_and_falls_back() {
    let f = Fixture::new();
    let probed = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = Arc::clone(&probed);
    let mut node = advert(A, 2);
    node.models.push(OTHER.to_owned());
    let generation = f.register(
        node.clone(),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            if is_probe(&job) {
                let model = job.body["model"].as_str().unwrap().to_owned();
                observed.lock().unwrap().push(model.clone());
                probe_ok(&job, &model, emit, 5);
            } else {
                finish(emit, Some(Fault::Broken));
            }
            Ok(())
        },
    );
    assert_eq!(
        request_model(&f.pool, OTHER, false, 300, &mut |_| true),
        Err(Fault::Broken)
    );
    let stop = stop_flag();
    advance_with(&f, generation, &advert(A, 2), 5);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(*probed.lock().unwrap(), vec![OTHER.to_owned()]);
    assert_eq!(f.pool.cooldown(A), 0);
    assert_eq!(f.pool.available(OTHER), 1);

    assert_eq!(
        request_model(&f.pool, OTHER, false, 300, &mut |_| true),
        Err(Fault::Broken)
    );
    assert!(f.pool.report(
        generation,
        qualified(node.clone(), 2, &[(MODEL, MODEL_VERSION, 2)])
    ));
    assert_eq!(f.pool.available(OTHER), 0);
    f.clock.seconds.store(10, Ordering::Relaxed);
    assert!(f.pool.heartbeat(generation, advert(A, 2)));
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(
        *probed.lock().unwrap(),
        vec![OTHER.to_owned(), MODEL.to_owned()]
    );
    assert_eq!(f.pool.cooldown(A), 0);
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.available(OTHER), 0);
}

// CS-07：探测期间资格升级或连接换代后，迟到的成功结果不能清除当前故障。
#[test]
fn late_probe_result_is_discarded_after_regrant_and_reconnect() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Mutex::new(release_rx);
    let generation = f.register(
        advert(A, 1),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            let call = observed.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                finish(emit, Some(Fault::Broken));
                return Ok(());
            }
            if call == 1 {
                assert_probe(&job, MODEL);
                start(emit);
                entered_tx.send(()).unwrap();
                recv(&release_rx.lock().unwrap());
                assert!(emit(probe_answer()));
                finish(emit, None);
                return Ok(());
            }
            probe_ok(&job, MODEL, emit, 4);
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    advance_with(&f, generation, &advert(A, 1), 5);
    let stop = stop_flag();
    let handles = f.pool.recover_due(&stop, &Intake::default());
    assert_eq!(handles.len(), 1);
    recv(&entered_rx);
    assert!(f.pool.report(generation, qualified(advert(A, 1), 2, &[])));
    assert!(f.pool.report(
        generation,
        qualified(advert(A, 1), 3, &[(MODEL, MODEL_VERSION, 3)])
    ));
    assert_eq!(f.pool.available(MODEL), 0);
    release_tx.send(()).unwrap();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.rows().1[0].state, "等待恢复试探");
    assert!(!f.pool.rows().1[0].ready);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(f.pool.available(MODEL), 1);

    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Mutex::new(release_rx);
    let first = f.register(
        advert(A, 1),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            let call = observed.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                finish(emit, Some(Fault::Broken));
                return Ok(());
            }
            assert_probe(&job, MODEL);
            start(emit);
            entered_tx.send(()).unwrap();
            recv(&release_rx.lock().unwrap());
            assert!(!emit(chunk("late")));
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    advance_with(&f, first, &advert(A, 1), 5);
    let stop = stop_flag();
    let handles = f.pool.recover_due(&stop, &Intake::default());
    assert_eq!(handles.len(), 1);
    recv(&entered_rx);
    f.pool.disconnect(A, first);
    let replacement = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&replacement);
    let current = f.register(
        advert(A, 1),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            seen.fetch_add(1, Ordering::Relaxed);
            probe_ok(&job, MODEL, emit, 6);
            Ok(())
        },
    );
    assert_eq!(f.pool.available(MODEL), 0);
    release_tx.send(()).unwrap();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.rows().1[0].state, "等待恢复试探");
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(replacement.load(Ordering::Relaxed), 1);
    assert_eq!(f.pool.available(MODEL), 1);
    assert!(f.pool.current(A, current));
}

// CS-07：未就绪、满载、刷新中或没有有效模型资格时不探测；条件解除后恢复。
#[test]
fn recovery_waits_for_ready_slot_refresh_and_grant() {
    for blocked in [
        Advert {
            ready: false,
            ..advert(A, 2)
        },
        Advert {
            old_load: 2,
            ..advert(A, 2)
        },
        Advert {
            refreshing: true,
            ..advert(A, 2)
        },
    ] {
        let (f, generation, calls) = failing_node();
        assert!(f.pool.heartbeat(generation, blocked.clone()));
        let stop = stop_flag();
        assert_eq!(recover(&f.pool, &stop), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(f.pool.cooldown(A), 5);
        advance_with(&f, generation, &blocked, 5);
        assert_eq!(recover(&f.pool, &stop), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(f.pool.available(MODEL), 0);
        assert!(f.pool.heartbeat(generation, advert(A, 2)));
        assert_eq!(recover(&f.pool, &stop), 1);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(f.pool.available(MODEL), 1);
    }

    let (f, generation, calls) = failing_node();
    assert!(f.pool.report(generation, qualified(advert(A, 2), 2, &[])));
    let stop = stop_flag();
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(f.pool.cooldown(A), 5);
    advance_with(&f, generation, &advert(A, 2), 5);
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(f.pool.report(
        generation,
        qualified(advert(A, 2), 3, &[(MODEL, MODEL_VERSION, 3)])
    ));
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 1);
}

// CS-07：额度与权限保护不被主动恢复绕过：额度等待不缩短、不做恢复探测、业务仍按原规则。
#[test]
fn quota_rate_and_permission_protections_survive_recovery() {
    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let generation = f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            let call = observed.fetch_add(1, Ordering::Relaxed);
            assert!(!is_probe(&job), "额度冷却不得被主动探测");
            start(emit);
            if call == 0 {
                finish(emit, Some(Fault::Quota(Some(30))));
            } else {
                assert!(emit(chunk("ok")));
                finish(emit, None);
            }
            Ok(())
        },
    );
    assert_eq!(
        f.dispatch(false, 300, &mut |_| true),
        Err(Fault::Quota(Some(30)))
    );
    assert_eq!(f.pool.cooldown(A), 30);
    let stop = stop_flag();
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(f.pool.cooldown(A), 30);
    advance_with(&f, generation, &advert(A, 2), 30);
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 1);

    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let generation = f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            let call = observed.fetch_add(1, Ordering::Relaxed);
            if !is_probe(&job) {
                start(emit);
                finish(emit, Some(Fault::Broken));
            } else if call == 1 {
                assert_probe(&job, MODEL);
                start(emit);
                finish(emit, Some(Fault::Rate(Some(30))));
            } else {
                probe_ok(&job, MODEL, emit, 2);
            }
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    // 客户请求的全局限流不归罪单机；这里验证恢复试探自身收到的等待提示。
    let stop = stop_flag();
    advance_with(&f, generation, &advert(A, 2), 5);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(f.pool.cooldown(A), 30);
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(f.pool.cooldown(A), 30);
    advance_with(&f, generation, &advert(A, 2), 30);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(f.pool.available(MODEL), 1);

    let f = Fixture::new();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            observed.fetch_add(1, Ordering::Relaxed);
            assert!(!is_probe(&job));
            start(emit);
            finish(emit, Some(Fault::Forbidden));
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Forbidden));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.cooldown(A), 0);
    let stop = stop_flag();
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn recovery_survives_daily_limit_and_upstream_quota_rejections() {
    for protection in [Fault::Limited, Fault::Quota(Some(30))] {
        let f = Fixture::new();
        let calls = AtomicU64::new(0);
        let generation = f.register(
            advert(A, 1),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                match calls.fetch_add(1, Ordering::Relaxed) {
                    0 => finish(emit, Some(Fault::Broken)),
                    1 => {
                        assert_probe(&job, MODEL);
                        if protection == Fault::Limited {
                            return Err(protection);
                        }
                        start(emit);
                        finish(emit, Some(protection));
                    }
                    _ if is_probe(&job) => probe_ok(&job, MODEL, emit, 4),
                    _ => {
                        start(emit);
                        finish(emit, None);
                    }
                }
                Ok(())
            },
        );
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
        let stop = stop_flag();
        advance_with(&f, generation, &advert(A, 1), 5);
        assert_eq!(recover(&f.pool, &stop), 1);
        assert_eq!(f.pool.available(MODEL), 0);
        if protection == Fault::Limited {
            assert_eq!(f.pool.rows().1[0].state, "今日已达限");
            assert_eq!(recover(&f.pool, &stop), 0);
            assert!(f.pool.heartbeat(generation, advert(A, 1)));
        } else {
            assert_eq!(f.pool.cooldown(A), 30);
            assert_eq!(recover(&f.pool, &stop), 0);
            advance_with(&f, generation, &advert(A, 1), 30);
        }
        assert_eq!(f.pool.rows().1[0].state, "等待恢复试探");
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Busy));
        assert_eq!(recover(&f.pool, &stop), 1);
        assert_eq!(f.pool.available(MODEL), 1);
        assert_eq!(f.dispatch(false, 300, &mut |_| true), Ok(()));
    }
}

#[test]
fn retry_after_floor_prevents_early_503_recovery() {
    let f = Fixture::new();
    let generation = f.register(
        advert(A, 1),
        |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            if is_probe(&job) {
                probe_ok(&job, MODEL, emit, 4);
            } else {
                start(emit);
                assert!(emit(Event::Finished(
                    Sample {
                        retry_after: Some(30),
                        ..Sample::default()
                    },
                    Some(Fault::Broken),
                )));
            }
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    let stop = stop_flag();
    assert_eq!(f.pool.cooldown(A), 30);
    assert_eq!(recover(&f.pool, &stop), 0);
    advance_with(&f, generation, &advert(A, 1), 29);
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(f.pool.cooldown(A), 1);
    advance_with(&f, generation, &advert(A, 1), 1);
    assert_eq!(recover(&f.pool, &stop), 1);
    assert_eq!(f.pool.available(MODEL), 1);
}

#[test]
fn successful_probe_at_daily_limit_does_not_restart_outage_acceleration() {
    let f = Fixture::new();
    let pool = Arc::downgrade(&f.pool);
    let b_generation = Uuid::new_v4();
    let b_calls = AtomicU64::new(0);
    register_verified(
        &f.pool,
        b_generation,
        advert(B, 1),
        "192.0.2.2",
        "",
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            match b_calls.fetch_add(1, Ordering::Relaxed) {
                0 => finish(emit, Some(Fault::Broken)),
                1 => probe_fail(&job, MODEL, emit),
                _ => {
                    assert_probe(&job, MODEL);
                    start(emit);
                    assert!(emit(probe_answer()));
                    assert!(emit(Event::Usage(tokens(5))));
                    let mut advert = advert(B, 1);
                    advert.limited = true;
                    assert!(pool.upgrade().unwrap().heartbeat(b_generation, advert));
                    finish(emit, None);
                }
            }
            Ok(())
        },
    );
    let a = f.register(
        advert(A, 1),
        |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            if is_probe(&job) {
                probe_fail(&job, MODEL, emit);
            } else {
                finish(emit, Some(Fault::Broken));
            }
            Ok(())
        },
    );
    assert!(f.dispatch(false, 300, &mut |_| true).is_err());
    let stop = stop_flag();
    advance_both(&f, a, b_generation, 5);
    assert_eq!(recover(&f.pool, &stop), 2);
    advance_both(&f, a, b_generation, 10);
    assert_eq!(recover(&f.pool, &stop), 2);
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.rows().1[1].state, "今日已达限");
    assert_eq!(f.pool.cooldown(A), 20);
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(f.pool.cooldown(A), 20);
}

#[test]
fn active_probes_are_listed_and_paused_during_exit_intake() {
    use jchtools_foundation::app_exit::Phase;

    let f = Fixture::new();
    let calls = AtomicU64::new(0);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let release_rx = Mutex::new(release_rx);
    let generation = f.register(
        advert(A, 2),
        move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                finish(emit, Some(Fault::Broken));
            } else {
                entered_tx.send(()).unwrap();
                recv(&release_rx.lock().unwrap());
                probe_ok(&job, MODEL, emit, 4);
            }
            Ok(())
        },
    );
    assert_eq!(f.dispatch(false, 300, &mut |_| true), Err(Fault::Broken));
    advance_with(&f, generation, &advert(A, 2), 5);
    let stop = stop_flag();
    let intake = Intake::default();
    let worker = f.pool.recover_due(&stop, &intake);
    recv(&entered_rx);
    let tasks = intake.phase(Phase::Prepare);
    release_tx.send(()).unwrap();
    for handle in worker {
        handle.join().unwrap();
    }
    assert_eq!(tasks, ["模型共享中心请求"]);
    assert!(intake.idle());

    let (f, generation, calls) = failing_node();
    advance_with(&f, generation, &advert(A, 2), 5);
    let blocked = f.pool.recover_due(&stop, &intake);
    assert!(blocked.is_empty());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(f.pool.available(MODEL), 0);
    intake.phase(Phase::Cancel);
    let resumed = f.pool.recover_due(&stop, &intake);
    assert_eq!(resumed.len(), 1);
    for handle in resumed {
        handle.join().unwrap();
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.available(MODEL), 1);
}

// CS-07：全池失去服务时仅首次把合格临时故障剩余等待缩到 1 秒，
// 可用节点恢复后下一次失去服务可再次加速。
#[test]
fn global_outage_accelerates_once_and_resets_after_available() {
    let f = Fixture::new();
    let probes = Arc::new(AtomicU64::new(0));
    let a_probe_ok = Arc::new(AtomicBool::new(false));
    let b_probe_ok = Arc::new(AtomicBool::new(false));
    let a = {
        let probes = Arc::clone(&probes);
        let ok = Arc::clone(&a_probe_ok);
        f.register(
            advert(A, 2),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                if is_probe(&job) {
                    probes.fetch_add(1, Ordering::Relaxed);
                    assert_probe(&job, MODEL);
                    start(emit);
                    if ok.load(Ordering::Relaxed) {
                        assert!(emit(probe_answer()));
                        assert!(emit(Event::Usage(tokens(2))));
                        finish(emit, None);
                    } else {
                        assert!(emit(Event::Usage(tokens(2))));
                        finish(emit, Some(Fault::Broken));
                    }
                } else {
                    finish(emit, Some(Fault::Broken));
                }
                Ok(())
            },
        )
    };
    let b = {
        let probes = Arc::clone(&probes);
        let ok = Arc::clone(&b_probe_ok);
        f.register(
            advert(B, 2),
            move |job: Job, emit: &mut Emit<'_>, _: &Cancel<'_>| {
                if is_probe(&job) {
                    probes.fetch_add(1, Ordering::Relaxed);
                    assert_probe(&job, MODEL);
                    start(emit);
                    if ok.load(Ordering::Relaxed) {
                        assert!(emit(probe_answer()));
                        assert!(emit(Event::Usage(tokens(2))));
                        finish(emit, None);
                    } else {
                        assert!(emit(Event::Usage(tokens(2))));
                        finish(emit, Some(Fault::Broken));
                    }
                } else {
                    finish(emit, Some(Fault::Broken));
                }
                Ok(())
            },
        )
    };
    assert!(f.dispatch(false, 300, &mut |_| true).is_err());
    assert_eq!(probes.load(Ordering::Relaxed), 0);
    assert_eq!(f.pool.cooldown(A), 5);
    assert_eq!(f.pool.cooldown(B), 5);
    let stop = stop_flag();

    // 首次到期扫描即使已经到期，也会消耗本次失去服务的加速名额。
    advance_both(&f, a, b, 5);
    assert_eq!(recover(&f.pool, &stop), 2);
    assert_eq!(probes.load(Ordering::Relaxed), 2);
    assert_eq!(f.pool.cooldown(A), 10);
    assert_eq!(f.pool.cooldown(B), 10);

    // 同一轮失去服务中后续等待不再加速。
    advance_both(&f, a, b, 2);
    assert_eq!(f.pool.cooldown(A), 8);
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(f.pool.cooldown(A), 8);
    assert_eq!(f.pool.cooldown(B), 8);

    advance_both(&f, a, b, 8);
    a_probe_ok.store(true, Ordering::Relaxed);
    assert_eq!(recover(&f.pool, &stop), 2);
    assert_eq!(probes.load(Ordering::Relaxed), 4);
    assert_eq!(f.pool.available(MODEL), 1);
    assert_eq!(f.pool.cooldown(A), 0);
    assert_eq!(f.pool.cooldown(B), 20);

    // 可用节点出现后重置加速：下一次失去服务会把所有合格临时故障缩到 1 秒。
    assert_eq!(recover(&f.pool, &stop), 0);
    assert!(f.dispatch(false, 300, &mut |_| true).is_err());
    assert_eq!(f.pool.available(MODEL), 0);
    assert_eq!(f.pool.cooldown(A), 5);
    assert_eq!(recover(&f.pool, &stop), 0);
    assert_eq!(f.pool.cooldown(A), 1);
    assert_eq!(f.pool.cooldown(B), 1);

    advance_both(&f, a, b, 1);
    b_probe_ok.store(true, Ordering::Relaxed);
    assert_eq!(recover(&f.pool, &stop), 2);
    assert_eq!(probes.load(Ordering::Relaxed), 6);
    assert_eq!(f.pool.available(MODEL), 2);
    assert_eq!(f.pool.cooldown(A), 0);
    assert_eq!(f.pool.cooldown(B), 0);
}
