use std::{sync::Barrier, thread};

use super::*;

pub(super) const JAN: i32 = 20_260_131;
pub(super) const FEB: i32 = 20_260_201;
pub(super) const A: Uuid = Uuid::from_u128(0xabcd_ef01_1000_0000_0000_0000_0000_0001);
pub(super) const B: Uuid = Uuid::from_u128(0xabcd_ef01_2000_0000_0000_0000_0000_0002);
pub(super) const EMPLOYEE: &str = "00000001";

fn amount(input: u64, output: u64, total: u64) -> Totals {
    Totals {
        input,
        output,
        total,
    }
}

fn sum(rows: &[UsageRow]) -> Totals {
    rows.iter().fold(Totals::default(), |sum, row| {
        let t = row.tokens;
        amount(
            sum.input + t.input,
            sum.output + t.output,
            sum.total + t.total,
        )
    })
}

fn reconcile(snapshot: &Snapshot) {
    for range in &snapshot.ranges {
        assert_eq!(sum(&range.employees), sum(&range.nodes));
    }
}

#[test]
fn cs11_cs12_cs13_cs15_restart_reconciles_and_late_usage_uses_original_date_and_node() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    ledger.register(A, "192.0.2.10", "").unwrap();
    ledger.register(B, "192.0.2.11", "demo001").unwrap();
    let before = ledger.snapshot(JAN).unwrap();
    assert_eq!(before.ranges[0].nodes.len(), 2);
    assert!(before.ranges[0].employees.is_empty());
    let a = Uuid::from_u128(1);
    let b = Uuid::from_u128(2);
    ledger.begin(a, A, EMPLOYEE, JAN).unwrap();
    ledger.begin(b, B, EMPLOYEE, FEB).unwrap();
    let b_usage = amount(56, 20, 80);
    ledger.settle(b, B, b_usage).unwrap();
    ledger
        .finish(
            b,
            B,
            Sample {
                success: true,
                ..Sample::default()
            },
        )
        .unwrap();
    drop(ledger);

    let ledger = Ledger::open(root.path()).unwrap();
    let recovered = ledger.snapshot(FEB).unwrap();
    reconcile(&recovered);
    assert_eq!(before.since, recovered.since);
    assert_eq!(recovered.ranges[2].nodes[0].login, "demo001");
    assert!(recovered.incomplete);
    assert_eq!(recovered.ranges.each_ref().map(|r| r.missing), [0, 0, 1]);
    assert_eq!(sum(&recovered.ranges[2].employees), b_usage);

    ledger.register(A, "192.0.2.11", "").unwrap();
    ledger.register(B, "192.0.2.10", "demo002").unwrap();
    let a_usage = amount(6, 14, 20);
    assert!(ledger.settle(a, B, a_usage).is_err());
    assert!(ledger.settle(Uuid::nil(), A, a_usage).is_err());
    ledger.settle(a, A, a_usage).unwrap();
    ledger.settle(a, A, b_usage).unwrap();
    let january = ledger.snapshot(JAN).unwrap();
    assert_eq!(sum(&january.ranges[0].employees), a_usage);
    assert_eq!(sum(&january.ranges[1].employees), a_usage);
    let february = ledger.snapshot(FEB).unwrap();
    reconcile(&february);
    assert!(!february.incomplete);
    assert_eq!(february.ranges[0].employees[0].tokens, b_usage);
    assert_eq!(february.ranges[1].employees[0].tokens, b_usage);
    let all = &february.ranges[2];
    assert_eq!(all.employees.len(), 1);
    assert_eq!(all.employees[0].id, EMPLOYEE);
    assert_eq!(all.employees[0].tokens, amount(62, 34, 100));
    assert_eq!(all.nodes[0].id, "abcdef012");
    assert_eq!(all.nodes[0].ip, "192.0.2.10");
    assert_eq!(all.nodes[0].login, "demo002");
    assert_eq!(all.nodes[0].tokens, b_usage);
    assert_eq!(all.nodes[1].id, "abcdef011");
    assert_eq!(all.nodes[1].ip, "192.0.2.11");
    assert_eq!(all.nodes[1].tokens, a_usage);

    ledger.register(B, "192.0.2.11", "").unwrap();
    let shared_ip = ledger.snapshot(FEB).unwrap();
    let nodes = &shared_ip.ranges[2].nodes;
    assert_eq!(nodes[0].ip, nodes[1].ip);
    assert_ne!(nodes[0].id, nodes[1].id);
    assert_eq!(nodes[0].tokens, b_usage);
    assert_eq!(nodes[1].tokens, a_usage);
}

#[test]
fn cs11_cs12_cs13_concurrent_settlement_and_duplicate_frames_reconcile() {
    const CLIENTS: u128 = 6;
    const REQUESTS: u128 = 8;
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let ids = [EMPLOYEE, "000002", "00000002"];
    ledger.register(A, "192.0.2.10", "").unwrap();
    ledger.register(B, "192.0.2.10", "").unwrap();
    let duplicate = Uuid::from_u128(1);
    let tokens = amount(11, 8, 19);
    ledger.begin(duplicate, A, EMPLOYEE, FEB).unwrap();
    let halfway = Barrier::new(usize::try_from(CLIENTS + 1).unwrap());
    thread::scope(|scope| {
        for client in 0..CLIENTS {
            let ledger = &ledger;
            let halfway = &halfway;
            scope.spawn(move || {
                let employee = ids[usize::try_from(client % 3).unwrap()];
                let node = if client % 2 == 0 { A } else { B };
                let run = |window: std::ops::Range<u128>| -> Result<(), String> {
                    for index in window {
                        let attempt = Uuid::from_u128(100 + client * REQUESTS + index);
                        ledger.begin(attempt, node, employee, FEB)?;
                        ledger.settle(attempt, node, tokens)?;
                    }
                    Ok(())
                };
                let first = ledger
                    .settle(duplicate, A, tokens)
                    .and_then(|()| run(0..REQUESTS / 2));
                halfway.wait();
                halfway.wait();
                first.unwrap();
                run(REQUESTS / 2..REQUESTS).unwrap();
            });
        }
        halfway.wait();
        let progress = ledger.snapshot(FEB);
        // 先放行工作线程，断言失败时也不能使 scoped join 等待屏障。
        halfway.wait();
        let progress = progress.unwrap();
        reconcile(&progress);
        assert_eq!(sum(&progress.ranges[2].employees), amount(275, 200, 475));
    });
    let final_snapshot = ledger.snapshot(FEB).unwrap();
    reconcile(&final_snapshot);
    let all = &final_snapshot.ranges[2];
    assert_eq!(all.employees.len(), 3);
    assert_eq!(all.employees[0].id, EMPLOYEE);
    assert_eq!(all.employees[0].tokens.total, 17 * 19);
    assert_eq!(all.employees[1].id, "00000002");
    assert_eq!(all.employees[2].id, "000002");
    assert_eq!(all.nodes[0].tokens.total, 25 * 19);
    assert_eq!(all.nodes[1].tokens.total, 24 * 19);
}

#[test]
fn cs12_cs13_settlement_failure_keeps_both_views_and_deduplication_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    ledger.register(A, "192.0.2.10", "").unwrap();
    let attempt = Uuid::from_u128(1);
    ledger.begin(attempt, A, EMPLOYEE, JAN).unwrap();
    ledger.finish(attempt, A, Sample::default()).unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_settlement AFTER UPDATE OF total ON attempts
         BEGIN SELECT RAISE(ABORT, '测试账本结算失败'); END;",
    )
    .unwrap();
    let tokens = amount(13, 7, 20);
    assert!(ledger.settle(attempt, A, tokens).is_err());
    let failed = ledger.snapshot(JAN).unwrap();
    reconcile(&failed);
    assert!(failed.incomplete);
    assert_eq!(failed.ranges[2].missing, 1);
    assert!(failed.ranges[2].employees.is_empty());
    assert_eq!(failed.ranges[2].nodes[0].tokens, Totals::default());

    db.execute_batch("DROP TRIGGER fail_settlement").unwrap();
    drop(ledger);
    let ledger = Ledger::open(root.path()).unwrap();
    let reopened = ledger.snapshot(JAN).unwrap();
    reconcile(&reopened);
    assert!(reopened.incomplete);
    assert_eq!(reopened.ranges.each_ref().map(|r| r.missing), [1, 1, 1]);
    assert!(reopened.ranges[2].employees.is_empty());
    assert_eq!(reopened.ranges[2].nodes[0].tokens, Totals::default());

    ledger.retry_local(JAN);
    let replayed = ledger.snapshot(JAN).unwrap();
    reconcile(&replayed);
    assert!(!replayed.incomplete);
    assert_eq!(replayed.ranges[2].employees[0].tokens, tokens);
    assert_eq!(replayed.ranges[2].nodes[0].tokens, tokens);
    ledger.settle(attempt, A, tokens).unwrap();
    ledger.settle(attempt, A, tokens).unwrap();
    drop(ledger);
    let ledger = Ledger::open(root.path()).unwrap();
    let recovered = ledger.snapshot(JAN).unwrap();
    reconcile(&recovered);
    assert!(!recovered.incomplete);
    assert_eq!(recovered.ranges[2].employees[0].tokens, tokens);
    assert_eq!(recovered.ranges[2].nodes[0].tokens, tokens);
}

#[test]
fn cs12_cs13_transient_settlement_failure_recovers_snapshot_completeness() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    ledger.register(A, "192.0.2.10", "").unwrap();
    let attempt = Uuid::from_u128(1);
    ledger.begin(attempt, A, EMPLOYEE, JAN).unwrap();
    ledger.finish(attempt, A, Sample::default()).unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_settlement AFTER UPDATE OF total ON attempts
         BEGIN SELECT RAISE(ABORT, '测试账本结算失败'); END;",
    )
    .unwrap();
    let tokens = amount(13, 7, 20);
    assert!(ledger.settle(attempt, A, tokens).is_err());
    let failed = ledger.snapshot(JAN).unwrap();
    assert!(failed.incomplete);
    assert_eq!(failed.ranges[2].missing, 1);
    db.execute_batch("DROP TRIGGER fail_settlement").unwrap();
    ledger.settle(attempt, A, tokens).unwrap();
    let recovered = ledger.snapshot(JAN).unwrap();
    reconcile(&recovered);
    assert_eq!(recovered.ranges.each_ref().map(|r| r.missing), [0, 0, 0]);
    assert!(!recovered.incomplete);
    assert_eq!(sum(&recovered.ranges[2].employees), tokens);
    assert_eq!(sum(&recovered.ranges[2].nodes), tokens);
}

#[test]
fn cs11_cs12_cs19_usage_keeps_account_history_after_allowlist_spelling_changes() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    ledger.register(A, "192.0.2.10", "").unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute("INSERT INTO allowed_accounts VALUES ('Dev_001')", [])
        .unwrap();

    let january = amount(2, 3, 5);
    let february = amount(7, 11, 18);
    let first = Uuid::from_u128(1);
    ledger.begin(first, A, "Dev_001", JAN).unwrap();
    ledger.settle(first, A, january).unwrap();

    db.execute("UPDATE allowed_accounts SET account = 'DEV_001'", [])
        .unwrap();
    let second = Uuid::from_u128(2);
    ledger.begin(second, A, "DEV_001", FEB).unwrap();
    ledger.settle(second, A, february).unwrap();

    db.execute("UPDATE allowed_accounts SET account = 'dev_001'", [])
        .unwrap();
    let old_period = ledger.snapshot(JAN).unwrap();
    for range in &old_period.ranges[..2] {
        assert_eq!(range.employees.len(), 1);
        assert_eq!(range.employees[0].id, "dev_001");
        assert_eq!(range.employees[0].tokens, january);
    }
    let updated = ledger.snapshot(FEB).unwrap();
    reconcile(&updated);
    for (range, tokens) in updated
        .ranges
        .iter()
        .zip([february, february, amount(9, 14, 23)])
    {
        assert_eq!(range.employees.len(), 1);
        assert_eq!(range.employees[0].id, "dev_001");
        assert_eq!(range.employees[0].tokens, tokens);
    }

    db.execute("DELETE FROM allowed_accounts", []).unwrap();
    let removed = ledger.snapshot(FEB).unwrap();
    reconcile(&removed);
    let all = &removed.ranges[2].employees;
    assert_eq!(all.len(), 1);
    assert!(matches!(all[0].id.as_str(), "Dev_001" | "DEV_001"));
    assert_eq!(all[0].tokens, amount(9, 14, 23));
}

#[test]
fn cs12_cs13_cs15_cs17_upgrades_legacy_history_and_preserves_late_settlement() {
    let root = tempfile::tempdir().unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    let [settled_a, settled_b, missing, in_flight, local_missing] =
        legacy_fixture::seed_legacy(&db);
    // 解密失败不得留下半成品；修复旧库后仍可重试整次迁移。
    assert!(
        Ledger::open_with_decryptor(root.path(), crate::codeagent::fake_decrypt_token).is_err()
    );
    legacy_fixture::repair_legacy_employee(&db);
    drop(db);

    let ledger =
        Ledger::open_with_decryptor(root.path(), crate::codeagent::fake_decrypt_token).unwrap();
    let january = ledger.snapshot(JAN).unwrap();
    reconcile(&january);
    assert_eq!(january.since, "2026-01-01T00:00:00+08:00");
    assert!(january.incomplete);
    assert_eq!(january.ranges.each_ref().map(|r| r.missing), [1, 1, 2]);
    let day = &january.ranges[0];
    assert_eq!(day.employees[0].id, "000001");
    assert_eq!(day.employees[0].tokens, amount(32, 10, 45));
    assert_eq!(day.employees[1].id, EMPLOYEE);
    assert_eq!(day.employees[1].tokens, amount(30, 10, 43));
    assert_eq!(day.nodes[0].ip, "192.0.2.10");
    assert_eq!(day.nodes[0].tokens, amount(32, 10, 45));
    assert_eq!(day.nodes[1].ip, "192.0.2.11");
    assert_eq!(day.nodes[1].tokens, amount(30, 10, 43));
    assert_eq!(ledger.today(JAN).unwrap(), (60, true));
    let metrics = ledger.metrics(JAN).unwrap();
    let a = &metrics[&A][0];
    let b = &metrics[&B][0];
    assert_eq!(
        (&*a.success, &*a.first, &*a.speed),
        ("100.0%", "200 ms", "10.0 Token/s")
    );
    assert_eq!((&*b.success, &*b.first, &*b.speed), ("0.0%", "125 ms", "—"));

    let late = amount(6, 14, 22);
    let duplicate = amount(90, 90, 180);
    ledger.settle(settled_a, A, duplicate).unwrap();
    ledger.settle(settled_b, B, duplicate).unwrap();
    ledger.settle(missing, A, late).unwrap();
    ledger.settle(missing, A, duplicate).unwrap();
    ledger.settle(in_flight, B, late).unwrap();
    ledger.local(local_missing, FEB, Some(late)).unwrap();
    let new_attempt = Uuid::from_u128(9);
    ledger.begin(new_attempt, A, EMPLOYEE, FEB).unwrap();
    ledger.settle(new_attempt, A, amount(2, 3, 5)).unwrap();
    drop(ledger);

    let ledger = Ledger::open(root.path()).unwrap();
    let february = ledger.snapshot(FEB).unwrap();
    reconcile(&february);
    assert!(!february.incomplete);
    assert_eq!(february.ranges.each_ref().map(|r| r.missing), [0, 0, 0]);
    assert_eq!(sum(&february.ranges[0].employees), amount(8, 17, 27));
    assert_eq!(sum(&february.ranges[1].employees), amount(8, 17, 27));
    assert_eq!(february.ranges[2].employees[0].id, EMPLOYEE);
    assert_eq!(february.ranges[2].employees[0].tokens, amount(38, 27, 70));
    assert_eq!(february.ranges[2].employees[1].id, "000001");
    assert_eq!(february.ranges[2].employees[1].tokens, amount(38, 24, 67));
    assert_eq!(february.ranges[2].nodes[0].tokens, amount(40, 27, 72));
    assert_eq!(february.ranges[2].nodes[1].tokens, amount(36, 24, 65));
    assert_eq!(ledger.metrics(FEB).unwrap()[&B][0].success, "—");
    let january = ledger.snapshot(JAN).unwrap();
    assert_eq!(sum(&january.ranges[0].employees), amount(68, 34, 110));
    assert_eq!(ledger.metrics(JAN).unwrap()[&A][0].speed, "16.0 Token/s");
    assert_eq!(ledger.today(JAN).unwrap(), (82, false));
    assert_eq!(ledger.today(FEB).unwrap(), (0, false));
}

#[test]
fn cs16_live_metrics_follow_new_nodes_completion_late_usage_and_calendar_changes() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    assert!(ledger.metrics(JAN).unwrap().is_empty());
    ledger.register(A, "192.0.2.10", "").unwrap();
    let attempt = Uuid::new_v4();
    ledger.begin(attempt, A, EMPLOYEE, JAN).unwrap();
    assert_eq!(ledger.metrics(JAN).unwrap()[&A][0].success, "—");
    ledger
        .finish(
            attempt,
            A,
            Sample {
                success: true,
                first_ms: Some(120),
                generation_ms: 2_000,
                ..Sample::default()
            },
        )
        .unwrap();
    let metrics = ledger.metrics(JAN).unwrap();
    assert_eq!(metrics[&A][0].success, "100.0%");
    assert_eq!(metrics[&A][0].speed, "—");
    ledger.settle(attempt, A, amount(2, 10, 12)).unwrap();
    for day in [JAN, JAN, FEB] {
        let metrics = ledger.metrics(day).unwrap();
        let [today, month, all] = &metrics[&A];
        assert_eq!(all.speed, "5.0 Token/s");
        for range in [today, month] {
            assert_eq!(range.speed, if day == JAN { "5.0 Token/s" } else { "—" });
        }
    }
}

#[test]
fn cs16_cached_metrics_follow_external_commits_and_surface_read_failures() {
    let root = tempfile::tempdir().unwrap();
    let reader = Ledger::open(root.path()).unwrap();
    let writer = Ledger::open(root.path()).unwrap();
    reader
        .db
        .lock()
        .unwrap()
        .busy_timeout(Duration::ZERO)
        .unwrap();
    writer.register(A, "192.0.2.10", "").unwrap();
    let attempt = Uuid::new_v4();
    writer.begin(attempt, A, EMPLOYEE, JAN).unwrap();
    assert_eq!(reader.metrics(JAN).unwrap()[&A][0].success, "—");
    writer
        .finish(
            attempt,
            A,
            Sample {
                success: true,
                ..Sample::default()
            },
        )
        .unwrap();
    assert_eq!(reader.metrics(JAN).unwrap()[&A][0].success, "100.0%");

    let mut db = writer.db.lock().unwrap();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .unwrap();
    assert!(reader.metrics(JAN).is_err());
    tx.rollback().unwrap();
    assert_eq!(reader.metrics(JAN).unwrap()[&A][0].success, "100.0%");
}

#[test]
fn cs16_metrics_weight_samples_across_days_and_exclude_unusable_samples() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    ledger.register(A, "192.0.2.10", "").unwrap();
    ledger.register(B, "192.0.2.11", "").unwrap();
    let old = JAN - 1;
    let samples = [
        (old, true, false, Some(300), 2_000, Some(30)),
        (old, false, false, None, 300, Some(400)),
        (JAN, true, false, Some(100), 1_000, Some(90)),
        (JAN, true, false, Some(200), 0, Some(20)),
        (JAN, true, false, Some(400), 500, None),
        (JAN, true, true, Some(9_999), 1_000, Some(999)),
    ];
    for (index, (day, success, cancelled, first_ms, generation_ms, output)) in
        samples.into_iter().enumerate()
    {
        let attempt = Uuid::from_u128(u128::try_from(index + 1).unwrap());
        ledger.begin(attempt, A, EMPLOYEE, day).unwrap();
        let sample = Sample {
            success,
            cancelled,
            first_ms,
            generation_ms,
            ..Sample::default()
        };
        if index == 0 {
            ledger.settle(attempt, A, amount(0, 30, 30)).unwrap();
        }
        ledger.finish(attempt, A, sample).unwrap();
        if let Some(output) = output {
            ledger
                .settle(attempt, A, amount(0, output, output))
                .unwrap();
        }
        ledger.finish(attempt, A, sample).unwrap();
    }
    drop(ledger);
    let ledger = Ledger::open(root.path()).unwrap();
    let metrics = ledger.metrics(JAN).unwrap();
    let [day, month, all] = &metrics[&A];
    assert_eq!(
        (&*day.success, &*day.first, &*day.speed),
        ("100.0%", "233 ms", "90.0 Token/s")
    );
    for range in [month, all] {
        assert_eq!(
            (&*range.success, &*range.first, &*range.speed),
            ("80.0%", "250 ms", "40.0 Token/s")
        );
    }
    let no_samples = ledger.metrics(FEB).unwrap();
    for range in [&no_samples[&A][0], &no_samples[&A][1], &no_samples[&B][2]] {
        assert_eq!(
            (&*range.success, &*range.first, &*range.speed),
            ("—", "—", "—")
        );
    }
}

#[test]
fn cs17_local_usage_persists_and_late_report_never_moves_days() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let a = Uuid::from_u128(1);
    let b = Uuid::from_u128(2);
    ledger.local(a, JAN, None).unwrap();
    ledger.local(b, JAN, Some(amount(28, 30, 60))).unwrap();
    assert_eq!(ledger.today(JAN).unwrap(), (60, true));
    drop(ledger);

    let ledger = Ledger::open(root.path()).unwrap();
    assert_eq!(ledger.today(JAN).unwrap(), (60, true));
    assert_eq!(ledger.today(FEB).unwrap(), (0, false));
    ledger.local(a, FEB, Some(amount(20, 30, 55))).unwrap();
    ledger.local(a, FEB, Some(amount(20, 30, 99))).unwrap();
    ledger.local(b, JAN, None).unwrap();
    assert_eq!(ledger.today(JAN).unwrap(), (115, false));
    assert_eq!(ledger.today(FEB).unwrap(), (0, false));
    let snapshot = ledger.snapshot(JAN).unwrap();
    assert!(snapshot.ranges[2].employees.is_empty());
    assert!(snapshot.ranges[2].nodes.is_empty());
}

#[test]
fn local_write_failure_rolls_back_amount_and_marks_subsequent_reads_incomplete() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let run = Uuid::new_v4();
    let usage = amount(2, 3, 5);
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_local BEFORE INSERT ON local_day
         BEGIN SELECT RAISE(ABORT, '拒绝本机用量'); END;",
    )
    .unwrap();
    assert_eq!(
        ledger.local(run, JAN, Some(usage)).unwrap_err(),
        "结算本机共享用量失败，共享用量可能不完整"
    );
    assert_eq!(ledger.today(JAN).unwrap(), (0, true));
    db.execute_batch("DROP TRIGGER reject_local").unwrap();
    ledger.local(run, JAN, Some(usage)).unwrap();
    // F24：同一尝试成功重试后，当日用量恢复完整，不再永久标不完整。
    assert_eq!(ledger.today(JAN).unwrap(), (5, false));
    assert!(!ledger.snapshot(JAN).unwrap().incomplete);
}

#[test]
fn cs17_transient_local_failure_recovers_today_completeness() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let attempt = Uuid::from_u128(1);
    ledger
        .local(Uuid::from_u128(2), JAN, Some(amount(2, 3, 5)))
        .unwrap();
    ledger.local(attempt, JAN, None).unwrap();
    assert_eq!(ledger.today(JAN).unwrap(), (5, true));
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    let usage = amount(2, 5, 7);
    for table in ["local_attempts", "local_day"] {
        db.execute_batch(&format!(
            "CREATE TRIGGER fail_pending_local BEFORE UPDATE OF total ON {table}
             BEGIN SELECT RAISE(ABORT, '测试本机用量更新失败'); END;",
        ))
        .unwrap();
        assert_eq!(
            ledger.local(attempt, JAN, Some(usage)).unwrap_err(),
            "结算本机共享用量失败，共享用量可能不完整"
        );
        assert_eq!(ledger.today(JAN).unwrap(), (5, true));
        db.execute_batch("DROP TRIGGER fail_pending_local").unwrap();
    }
    drop(ledger);
    let ledger = Ledger::open(root.path()).unwrap();
    assert_eq!(ledger.today(JAN).unwrap(), (5, true));
    assert_eq!(ledger.today(FEB).unwrap(), (0, false));
    // 如果只提交了尝试明细、没有提交日用量，重试会误以为该尝试已经结算。
    ledger.local(attempt, JAN, Some(usage)).unwrap();
    assert_eq!(ledger.today(JAN).unwrap(), (12, false));
    ledger.local(attempt, JAN, Some(usage)).unwrap();
    drop(ledger);
    let ledger = Ledger::open(root.path()).unwrap();
    assert_eq!(ledger.today(JAN).unwrap(), (12, false));
}

#[test]
fn cs17_replays_original_totals_after_restart_without_double_charging() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    ledger.local(A, JAN, None).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_charge BEFORE UPDATE OF total ON local_day
         BEGIN SELECT RAISE(ABORT, '拒绝结算'); END;",
    ).unwrap();
    assert!(ledger.local(A, JAN, Some(amount(2, 5, 7))).is_err());
    assert!(ledger.local(B, JAN, Some(amount(3, 4, 7))).is_err());
    // 晚到的登记不能覆盖已收到的最终用量。
    ledger.local(A, JAN, None).unwrap();
    drop(ledger);

    let ledger = Ledger::open(root.path()).unwrap();
    assert!(ledger.local_write_failed(JAN));
    assert!(!ledger.local_write_failed(FEB));
    ledger.retry_local(JAN);
    assert!(ledger.local_write_failed(JAN));
    db.execute_batch("DROP TRIGGER reject_charge").unwrap();
    ledger.local(A, JAN, Some(amount(2, 5, 7))).unwrap();
    assert!(ledger.local_write_failed(JAN));
    ledger.retry_local(FEB);
    assert_eq!(ledger.today(JAN).unwrap(), (14, false));
    assert_eq!(ledger.today(FEB).unwrap(), (0, false));
    drop(ledger);

    let ledger = Ledger::open(root.path()).unwrap();
    ledger.retry_local(FEB);
    assert_eq!(ledger.today(JAN).unwrap(), (14, false));
    assert!(!ledger.local_write_failed(JAN));
}

#[test]
fn cs17_replay_isolates_failed_charge_and_commits_other_days_across_restart() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_all BEFORE INSERT ON local_day
         BEGIN SELECT RAISE(ABORT, '全部暂停'); END;",
    ).unwrap();
    let third = Uuid::new_v4();
    for (id, day, total) in [(A, JAN, 7), (B, FEB, 11), (third, JAN, 5)] {
        assert!(ledger.local(id, day, Some(amount(1, total - 1, total))).is_err());
    }
    db.execute_batch(
        "DROP TRIGGER reject_all;
         CREATE TRIGGER reject_one BEFORE INSERT ON local_day WHEN NEW.total = 7
         BEGIN SELECT RAISE(ABORT, '仅一条无法入账'); END;",
    ).unwrap();
    ledger.retry_local(FEB);
    assert_eq!(ledger.today(JAN).unwrap(), (5, true));
    assert_eq!(ledger.today(FEB).unwrap(), (11, false));
    drop(ledger);

    let ledger = Ledger::open(root.path()).unwrap();
    assert!(ledger.local_write_failed(JAN));
    assert!(!ledger.local_write_failed(FEB));
    db.execute_batch("DROP TRIGGER reject_one").unwrap();
    ledger.retry_local(FEB);
    assert_eq!(ledger.today(JAN).unwrap(), (12, false));
    assert_eq!(ledger.today(FEB).unwrap(), (11, false));
}

#[test]
fn cs17_out_of_range_charge_cannot_block_a_valid_charge() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    assert!(ledger.local(A, JAN, Some(amount(1, u64::MAX - 1, u64::MAX))).is_err());
    db.execute_batch(
        "CREATE TRIGGER reject_total BEFORE INSERT ON local_day
         BEGIN SELECT RAISE(ABORT, '暂时无法入账'); END;",
    ).unwrap();
    assert!(ledger.local(B, FEB, Some(amount(1, 2, 3))).is_err());
    db.execute_batch("DROP TRIGGER reject_total").unwrap();
    ledger.retry_local(FEB);
    assert_eq!(ledger.today(JAN).unwrap(), (0, true));
    assert_eq!(ledger.today(FEB).unwrap(), (3, false));
}

#[test]
fn cs17_unrecorded_local_failure_keeps_only_its_day_incomplete() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_local BEFORE INSERT ON local_day
         BEGIN SELECT RAISE(ABORT, '拒绝本机用量'); END;",
    )
    .unwrap();
    let lost = Uuid::from_u128(1);
    assert!(ledger.local(lost, JAN, Some(amount(2, 3, 5))).is_err());
    assert_eq!(ledger.today(JAN).unwrap(), (0, true));
    db.execute_batch("DROP TRIGGER reject_local").unwrap();
    // 首次入账即失败，未留下待结算记录；这里只验证当前进程可见的缺失提示。
    // 后续成功结算不能掩盖先前未补录的真实丢样。
    ledger
        .local(Uuid::from_u128(2), JAN, Some(amount(1, 1, 2)))
        .unwrap();
    assert_eq!(ledger.today(JAN).unwrap(), (2, true));
    assert_eq!(ledger.today(FEB).unwrap(), (0, false));
    assert!(!ledger.snapshot(JAN).unwrap().incomplete);
}

#[test]
fn reports_are_bound_to_original_node_but_account_edits_do_not_delete_usage() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute("INSERT INTO allowed_accounts VALUES ('Demo_1')", []).unwrap();
    assert_eq!(ledger.accounts().unwrap(), ["Demo_1"]);
    let employee = ledger.allowed_account("DEMO_1").unwrap().unwrap();
    ledger.register(A, "192.0.2.1", "first_user").unwrap();
    ledger.register(B, "192.0.2.2", "other_user").unwrap();
    let run = Uuid::new_v4();
    ledger.begin(run, A, &employee, JAN).unwrap();
    assert_eq!(
        ledger.settle(run, B, amount(3, 7, 10)).unwrap_err(),
        "用量报告不属于该节点的已知尝试"
    );
    ledger.settle(run, A, amount(2, 3, 5)).unwrap();
    ledger.register(A, "192.0.2.3", "").unwrap();
    db.execute("DELETE FROM allowed_accounts", []).unwrap();
    assert!(ledger.accounts().unwrap().is_empty());
    assert!(ledger.allowed_account("DEMO_1").unwrap().is_none());
    let snapshot = ledger.snapshot(JAN).unwrap();
    let range = &snapshot.ranges[0];
    assert_eq!((range.employees[0].id.as_str(), range.employees[0].tokens.total), ("Demo_1", 5));
    assert_eq!((range.nodes[0].ip.as_str(), range.nodes[0].login.as_str(), range.nodes[0].tokens.total), ("192.0.2.3", "", 5));
    assert_eq!((range.nodes[1].login.as_str(), range.nodes[1].tokens.total), ("other_user", 0));
}

#[test]
fn storage_errors_are_returned_without_overwriting_existing_files() {
    let root = tempfile::tempdir().unwrap();
    let child = root.path().join("file");
    std::fs::write(&child, "existing").unwrap();
    assert_eq!(Ledger::open(&child).err().as_deref(), Some("无法创建共享用量目录"));
    let corrupt = root.path().join("sharing-usage.sqlite3");
    std::fs::write(&corrupt, "not a database").unwrap();
    assert_eq!(Ledger::open(root.path()).err().as_deref(), Some("打开失败，共享用量可能不完整"));
    assert_eq!(std::fs::read_to_string(corrupt).unwrap(), "not a database");
}

#[test]
fn poisoned_store_reports_unavailable_instead_of_returning_empty_data() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    let _ = std::panic::catch_unwind(|| {
        let _guard = ledger.db.lock().unwrap();
        panic!("账本操作异常");
    });
    assert_eq!(ledger.accounts().unwrap_err(), "白名单存储不可用");
    assert_eq!(ledger.allowed_account("Demo_1").unwrap_err(), "白名单存储不可用");
    assert_eq!(ledger.snapshot(JAN).err().as_deref(), Some("读取统计失败，共享用量可能不完整"));
    assert_eq!(ledger.today(JAN).unwrap_err(), "读取本机共享用量失败，共享用量可能不完整");
}

#[test]
fn center_probe_usage_is_retained_outside_both_customer_views() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    ledger.register(A, "192.0.2.10", "").unwrap();
    ledger.register(B, "192.0.2.11", "demo001").unwrap();
    let customer = Uuid::from_u128(1);
    ledger.begin(customer, A, EMPLOYEE, JAN).unwrap();
    ledger.settle(customer, A, amount(6, 4, 10)).unwrap();
    ledger
        .finish(
            customer,
            A,
            Sample {
                success: true,
                cancelled: false,
                first_ms: Some(100),
                generation_ms: 20,
                ..Sample::default()
            },
        )
        .unwrap();

    let first = Uuid::from_u128(2);
    let second = Uuid::from_u128(3);
    let pending = Uuid::from_u128(4);
    ledger.probe(first, A, JAN, None).unwrap();
    ledger.probe(first, A, JAN, Some(amount(6, 4, 10))).unwrap();
    // 重复探测帧和迟到补报都只结算一次。
    ledger.probe(first, A, JAN, Some(amount(99, 99, 198))).unwrap();
    ledger.settle(first, A, amount(99, 99, 198)).unwrap();
    ledger.probe(second, B, JAN, Some(amount(3, 2, 5))).unwrap();
    ledger.probe(pending, A, JAN, None).unwrap();
    ledger.settle(pending, A, amount(1, 1, 2)).unwrap();
    ledger.settle(pending, A, amount(99, 99, 198)).unwrap();
    assert_eq!(
        ledger.probe(first, B, JAN, None).unwrap_err(),
        "用量报告不属于该节点的已知探测"
    );
    assert_eq!(
        ledger.probe(second, A, JAN, Some(amount(1, 1, 2))).unwrap_err(),
        "用量报告不属于该节点的已知探测"
    );
    assert_eq!(
        ledger.settle(second, A, amount(1, 1, 2)).unwrap_err(),
        "用量报告不属于该节点的已知尝试"
    );
    assert_eq!(
        ledger.settle(Uuid::from_u128(0xdead), A, amount(1, 1, 2)).unwrap_err(),
        "用量报告不属于该节点的已知尝试"
    );

    let snapshot = ledger.snapshot(JAN).unwrap();
    assert!(!snapshot.incomplete);
    for range in &snapshot.ranges {
        assert_eq!(range.missing, 0);
        assert_eq!(sum(&range.employees), amount(6, 4, 10));
        assert_eq!(range.employees.len(), 1);
        assert_eq!(range.employees[0].id, EMPLOYEE);
        assert_eq!(range.nodes.len(), 2);
        assert_eq!(range.nodes[0].ip, "192.0.2.10");
        assert_eq!(range.nodes[0].tokens, amount(6, 4, 10));
        assert_eq!(range.nodes[1].ip, "192.0.2.11");
        assert_eq!(range.nodes[1].tokens, Totals::default());
        assert_eq!(sum(&range.nodes), sum(&range.employees));
    }
    let metrics = ledger.metrics(JAN).unwrap();
    let a = &metrics[&A][0];
    assert_eq!(
        (&*a.success, &*a.first, &*a.speed),
        ("100.0%", "100 ms", "200.0 Token/s")
    );
    let b = &metrics[&B][0];
    assert_eq!(
        (&*b.success, &*b.first, &*b.speed),
        ("—", "—", "—")
    );
    // 中心探测账本独立；节点执行路径另通过 local 记录本机限额。
    assert_eq!(ledger.today(JAN).unwrap(), (0, false));

    drop(ledger);
    let ledger = Ledger::open(root.path()).unwrap();
    let recovered = ledger.snapshot(JAN).unwrap();
    assert!(!recovered.incomplete);
    assert_eq!(sum(&recovered.ranges[2].employees), amount(6, 4, 10));
    assert_eq!(recovered.ranges[2].nodes[0].tokens, amount(6, 4, 10));
    assert_eq!(recovered.ranges[2].nodes[1].tokens, Totals::default());
    reconcile(&recovered);
    let probes = ledger
        .run("读取探测用量", |db| {
            let mut statement =
                db.prepare("SELECT input, output, total FROM probe_usage ORDER BY id")?;
            let mut rows = statement.query([])?;
            let mut recorded = Vec::new();
            while let Some(row) = rows.next()? {
                recorded.push(totals(row, 0)?);
            }
            Ok(recorded)
        })
        .unwrap();
    assert_eq!(probes, [amount(6, 4, 10), amount(3, 2, 5), amount(1, 1, 2)]);
    let a = &ledger.metrics(JAN).unwrap()[&A][0];
    assert_eq!(
        (&*a.success, &*a.first, &*a.speed),
        ("100.0%", "100 ms", "200.0 Token/s")
    );
}

#[test]
fn existing_usage_database_gains_probe_usage_on_reopen() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(root.path()).unwrap();
    ledger.register(A, "192.0.2.10", "").unwrap();
    let customer = Uuid::from_u128(1);
    ledger.begin(customer, A, EMPLOYEE, JAN).unwrap();
    ledger.settle(customer, A, amount(2, 3, 5)).unwrap();
    drop(ledger);

    let db = Connection::open(root.path().join("sharing-usage.sqlite3")).unwrap();
    db.execute("DROP TABLE probe_usage", []).unwrap();
    drop(db);

    let ledger = Ledger::open(root.path()).unwrap();
    let probe = Uuid::from_u128(2);
    ledger
        .probe(probe, A, JAN, Some(amount(4, 1, 5)))
        .unwrap();
    let snapshot = ledger.snapshot(JAN).unwrap();
    let range = &snapshot.ranges[0];
    assert_eq!(sum(&range.employees), amount(2, 3, 5));
    assert_eq!(range.nodes[0].tokens, amount(2, 3, 5));
    let recorded = ledger
        .run("读取探测用量", |db| {
            Ok(db.query_row(
                "SELECT total FROM probe_usage WHERE id = ?1",
                [bytes(&probe)],
                |row| row.get::<_, u64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(recorded, 5);
}
