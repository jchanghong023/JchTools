use super::*;
use chrono::FixedOffset;
use std::{cell::Cell, io};

#[test]
fn history_uses_center_days_and_current_names_without_merging_accounts() {
    let temp = tempfile::tempdir().unwrap();
    let open = || allowlist::open_ledger(temp.path());
    assert!(load_report(true, open).unwrap().is_empty());
    let db = open().unwrap();
    let local = FixedOffset::east_opt(8 * 3600).unwrap();
    let at = |day, hour, minute| local.with_ymd_and_hms(2026, 1, day, hour, minute, 0).unwrap();
    for (account, product, version, received) in [
        ("Demo_001", "OMP", "1", at(1, 23, 58)),
        ("DEMO_001", "OMP", "2", at(1, 23, 59)),
        ("demo_001", "OMP", "1-delayed", at(1, 23, 57)),
        ("DEMO_001", "OMP", "3", at(2, 0, 1)),
        ("DEMO_001", PRODUCT, "2", at(2, 0, 1)),
        ("0002", "OMP", "2", at(2, 0, 1)),
        ("0003", "OMP", "2", at(2, 0, 1)),
    ] {
        record(&db, &Submission {
            account: account.into(), product: product.into(), version: version.into(),
        }, &received).unwrap();
    }
    let (version, received): (String, i64) = db.query_row(
        "SELECT version, received_at FROM software_usage_days
         WHERE account = 'demo_001' AND day = '2026-01-01' AND product = 'OMP'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!((version.as_str(), received), ("2", at(1, 23, 59).timestamp_micros()));

    db.execute("INSERT INTO allowed_accounts(account) VALUES ('DEMO_001'), ('0002'), ('0003')", []).unwrap();
    db.execute("INSERT INTO allowed_account_names(account, name) VALUES ('Demo_001', '样例甲'), ('0002', '样例甲')", []).unwrap();
    drop(db);

    let row = |person: &str, product: &str, days| SoftwareUsageRow {
        person: person.into(), product: product.into(), days,
    };
    assert_eq!(load_report(true, open).unwrap(), [
        row("样例甲（0002）", "OMP", 1),
        row("0003", "OMP", 1),
        row("样例甲（demo_001）", "OMP", 2),
        row("样例甲（demo_001）", PRODUCT, 1),
    ]);
    let db = open().unwrap();
    db.execute("DELETE FROM allowed_accounts WHERE account = '0002'", []).unwrap();
    db.execute("UPDATE allowed_account_names SET name = '样例乙' WHERE account = 'DEMO_001'", []).unwrap();
    assert_eq!(load_report(true, open).unwrap(), [
        row("0002", "OMP", 1),
        row("0003", "OMP", 1),
        row("样例乙（demo_001）", "OMP", 2),
        row("样例乙（demo_001）", PRODUCT, 1),
    ]);
}

#[test]
fn concurrent_reports_from_separate_connections_count_one_day() {
    let temp = tempfile::tempdir().unwrap();
    let open = || allowlist::open_ledger(temp.path()).unwrap();
    open().execute_batch(SCHEMA).unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for (account, version, minute) in [("Demo_001", "1", 0), ("DEMO_001", "2", 1)] {
            let (open, start) = (&open, &start);
            scope.spawn(move || {
                start.wait();
                let db = open();
                let at = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 12, minute, 0).unwrap();
                record(&db, &Submission {
                    account: account.into(), product: "OMP".into(), version: version.into(),
                }, &at).unwrap();
            });
        }
    });
    assert_eq!(load_report(true, || Ok(open())).unwrap(), [SoftwareUsageRow {
        person: "demo_001".into(), product: "OMP".into(), days: 1,
    }]);
}

#[test]
fn report_rejects_remote_access_and_distinguishes_storage_failure_from_empty() {
    assert!(load_report(false, || panic!("普通节点不应打开中心账本"))
        .unwrap_err().contains("仅中心本机"));
    let broken = Connection::open_in_memory().unwrap();
    assert_eq!(load_report(true, || Ok(broken)).unwrap_err(), REPORT_UNAVAILABLE);
}

#[test]
fn daily_attempt_is_consumed_before_transport_even_on_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("attempts.sqlite3");
    let day = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let sent = Cell::new(0);
    let cycle = |account: Option<&str>, run_day, version| {
        report_with(
            || account.map(str::to_owned),
            version,
            run_day,
            |account, day| claim(&path, account, day).map_err(|error| error.to_string()),
            |submission| {
                assert_eq!(Some(submission.account.as_ref()), account);
                assert_eq!(submission.product, PRODUCT);
                assert_eq!(submission.version, "1.0.0");
                let account_key = submission.account.to_ascii_uppercase();
                assert!(
                    !claim(&path, &account_key, run_day).unwrap(),
                    "必须先写本日状态"
                );
                sent.set(sent.get() + 1);
                if sent.get() == 1 {
                    Err(io::ErrorKind::TimedOut.into())
                } else {
                    Ok(204)
                }
            },
        );
    };
    cycle(None, day, "1.0.0");
    cycle(Some("SYSTEM"), day, "1.0.0");
    cycle(Some("Demo-001"), day, "1.0.0");
    cycle(Some("Demo_001"), day, "");
    assert!(!path.exists());
    cycle(Some("Demo_001"), day, "1.0.0");
    cycle(Some("DEMO_001"), day, "1.0.0");
    assert_eq!(sent.get(), 1);
    cycle(Some("DEMO_001"), day.succ_opt().unwrap(), "1.0.0");
    cycle(Some("Demo_001"), day, "1.0.0");
    assert_eq!(sent.get(), 2);
    cycle(Some("Demo_002"), day, "1.0.0");
    assert_eq!(sent.get(), 3, "另一位用户的当天上报不应受影响");
    cycle(Some("DEMO_002"), day, "1.0.0");
    assert_eq!(sent.get(), 3);
    report_with(
        || Some("demo_001".into()),
        "1.0.0",
        day,
        |_, _| Err("磁盘不可用".into()),
        |_| panic!("无持久化状态时不应发送"),
    );
}
