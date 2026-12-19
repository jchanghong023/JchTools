use rusqlite::{params, Connection};
use uuid::Uuid;

use super::tests::{A, B, EMPLOYEE, FEB, JAN};

const SECOND_DIGEST: &[u8] = &[2; 32];

pub(super) fn seed_legacy(db: &Connection) -> [Uuid; 5] {
    db.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    db.execute_batch(include_str!("legacy.sql")).unwrap();
    let key = legacy_encrypt(&"00".repeat(32));
    db.execute(
        "INSERT INTO metadata VALUES (1, '2026-01-01T00:00:00+08:00', ?1)",
        [key],
    )
    .unwrap();
    let first_digest = &[1_u8; 32][..];
    db.execute(
        "INSERT INTO employees VALUES (?1, ?2), (?3, ?4)",
        params![
            first_digest,
            legacy_encrypt(EMPLOYEE),
            SECOND_DIGEST,
            [0_u8].as_slice()
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO nodes VALUES (?1, '192.0.2.10'), (?2, '192.0.2.11')",
        params![A.as_bytes().as_slice(), B.as_bytes().as_slice()],
    )
    .unwrap();
    let [settled_a, settled_b, missing, in_flight, local_missing] =
        [1, 2, 3, 4, 7].map(Uuid::from_u128);
    db.execute(
        "INSERT INTO attempts VALUES
         (?1, ?5, ?8, ?9, 1, 10, 1000), (?2, ?6, ?7, ?9, 1, 10, NULL),
         (?3, ?5, ?7, ?9, 1, NULL, 500), (?4, ?6, ?8, ?10, 0, NULL, NULL)",
        params![
            settled_a.as_bytes().as_slice(),
            settled_b.as_bytes().as_slice(),
            missing.as_bytes().as_slice(),
            in_flight.as_bytes().as_slice(),
            A.as_bytes().as_slice(),
            B.as_bytes().as_slice(),
            first_digest,
            SECOND_DIGEST,
            JAN,
            FEB,
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO employee_day VALUES (?1, ?2, 30, 10, 43), (?1, ?3, 32, 10, 45)",
        params![JAN, first_digest, SECOND_DIGEST],
    )
    .unwrap();
    db.execute(
        "INSERT INTO node_day VALUES
         (?1, ?2, 32, 10, 45, 2, 2, 2, 400, 10, 1000),
         (?1, ?3, 30, 10, 43, 1, 0, 1, 125, 0, 0)",
        params![JAN, A.as_bytes().as_slice(), B.as_bytes().as_slice()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO local_attempts VALUES (?1, ?3, 60), (?2, ?3, NULL)",
        params![
            Uuid::from_u128(6).as_bytes().as_slice(),
            local_missing.as_bytes().as_slice(),
            JAN
        ],
    )
    .unwrap();
    db.execute("INSERT INTO local_day VALUES (?1, 60, 1)", [JAN])
        .unwrap();
    [settled_a, settled_b, missing, in_flight, local_missing]
}

pub(super) fn repair_legacy_employee(db: &Connection) {
    db.execute(
        "UPDATE employees SET protected_id = ?2 WHERE id = ?1",
        params![SECOND_DIGEST, legacy_encrypt("000001")],
    )
    .unwrap();
}

/// 旧库夹具的“加密”：只经测试替身加标记，不调用真实 DPAPI。
fn legacy_encrypt(value: &str) -> Vec<u8> {
    crate::codeagent::fake_protect(value.as_bytes())
}
