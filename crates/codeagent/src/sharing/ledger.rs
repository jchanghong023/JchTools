use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Mutex,
    time::Duration,
};

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use uuid::Uuid;

use super::{Metric, RangeData, Sample, Snapshot, Totals, UsageRow};

mod local;
mod migration;
pub(super) mod pending;

#[cfg(test)]
mod legacy_fixture;
#[cfg(test)]
mod tests;

const SCHEMA: &str = include_str!("ledger.sql");

#[derive(Debug)]
enum StorageError {
    Sql(rusqlite::Error),
    LegacyEmployee,
    Lock,
}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

type Stored<T> = Result<T, StorageError>;

type Metrics = HashMap<Uuid, [Metric; 3]>;

struct CachedMetrics {
    day: i32,
    data_version: i64,
    values: Metrics,
}

pub(super) struct Ledger {
    db: Mutex<Connection>,
    // 仅在持有数据库锁时访问，指标写入与缓存失效对读取方原子可见。
    metrics: Mutex<Option<CachedMetrics>>,
    since: String,
    /// 尚未被成功写入覆盖的共享写入目标（尝试或节点），仅用于提示统计可能不完整。
    center_failed: Mutex<HashSet<Uuid>>,
    local_failed: Mutex<local::Backlog>,
    pending: Mutex<pending::Pending>,
}

struct NodeLabel {
    uuid: Uuid,
    id: String,
    ip: String,
    login: String,
}

impl Ledger {
    pub(super) fn open(root: &Path) -> Result<Self, String> {
        Self::open_inner(root, &crate::codeagent::decrypt_token)
    }

    /// 测试替身入口：历史解密失败/成功分类在迁移层验证，不调用真实 DPAPI。
    #[cfg(test)]
    pub(super) fn open_with_decryptor(
        root: &Path,
        decrypt: impl Fn(&[u8]) -> Result<String, crate::codeagent::CheckResult>,
    ) -> Result<Self, String> {
        Self::open_inner(root, &decrypt)
    }

    fn open_inner(
        root: &Path,
        decrypt: &dyn Fn(&[u8]) -> Result<String, crate::codeagent::CheckResult>,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(root).map_err(|_| "无法创建共享用量目录".to_owned())?;
        let backlog = local::Backlog::load(root)?;
        let pending = pending::Pending::open(root, false)?;
        Self::initialize(root, decrypt, backlog, pending).map_err(|error| report("打开", error))
    }

    fn initialize(
        root: &Path,
        decrypt: &dyn Fn(&[u8]) -> Result<String, crate::codeagent::CheckResult>,
        backlog: local::Backlog,
        pending: pending::Pending,
    ) -> Stored<Self> {
        let mut db = Connection::open(root.join("sharing-usage.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch("PRAGMA foreign_keys = ON;")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("allowlist.sql"))?;
        tx.execute_batch(super::software_usage::SCHEMA)?;
        let legacy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'employees')",
            [],
            |row| row.get(0),
        )?;
        if legacy {
            migration::upgrade(&tx, decrypt)?;
        } else {
            tx.execute_batch(SCHEMA)?;
        }
        tx.execute(
            "INSERT INTO metadata VALUES (1, ?1) ON CONFLICT(singleton) DO NOTHING",
            [timestamp()],
        )?;
        let since = tx.query_row("SELECT since FROM metadata", [], |row| row.get(0))?;
        // 上次后台异常退出，未结束的尝试没有足够信息生成性能样本。
        tx.execute("UPDATE attempts SET completed = 1 WHERE completed = 0", [])?;
        tx.commit()?;
        Ok(Self {
            db: Mutex::new(db),
            metrics: Mutex::new(None),
            since,
            center_failed: Mutex::new(HashSet::new()),
            local_failed: Mutex::new(backlog),
            pending: Mutex::new(pending),
        })
    }

    pub(super) fn allowed_account(&self, name: &str) -> Result<Option<String>, String> {
        let db = self.db.lock().map_err(|_| "白名单存储不可用")?;
        super::allowlist::lookup(&db, name)
    }

    pub(super) fn accounts(&self) -> Result<Vec<String>, String> {
        let db = self.db.lock().map_err(|_| "白名单存储不可用")?;
        super::allowlist::list(&db)
    }

    pub(super) fn record_software_usage(
        &self,
        submission: &super::software_usage::Submission<'_>,
        received: &chrono::DateTime<chrono::Local>,
    ) -> Result<(), String> {
        let db = self.db.lock().map_err(|_| report("记录软件使用", StorageError::Lock))?;
        super::software_usage::record(&db, submission, received)
            .map_err(|error| report("记录软件使用", error.into()))
    }

    pub(super) fn register(&self, id: Uuid, ip: &str, login: &str) -> Result<(), String> {
        self.center_write(id, "记录节点", |db| {
            let tx = db.transaction()?;
            tx.execute(
                "INSERT INTO nodes VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET ip = excluded.ip",
                params![bytes(&id), ip],
            )?;
            // 重连缺失用户名时清除旧关联，避免为另一登录会话展示过期身份。
            if login.is_empty() {
                tx.execute("DELETE FROM node_logins WHERE node = ?1", [bytes(&id)])?;
            } else {
                tx.execute(
                    "INSERT INTO node_logins(node, login) VALUES (?1, ?2)
                     ON CONFLICT(node) DO UPDATE SET login = excluded.login",
                    params![bytes(&id), login],
                )?;
            }
            tx.commit()?;
            *shared(&self.metrics) = None;
            Ok(true)
        })?;
        Ok(())
    }

    pub(super) fn begin(
        &self,
        attempt: Uuid,
        id: Uuid,
        employee: &str,
        day: i32,
    ) -> Result<(), String> {
        // 记录成功才允许节点提交上游请求；写入失败不代表真实用量缺失。
        self.run("记录尝试", |db| {
            db.execute(
                "INSERT INTO attempts(id, node, employee, day) VALUES (?1, ?2, ?3, ?4)",
                params![bytes(&attempt), bytes(&id), employee, day],
            )?;
            Ok(())
        })
    }

    /// 中心确认与 POST 之间跨日或达限，只能改动同一节点尚未结算的预登记。
    pub(super) fn revise_admission(
        &self,
        attempt: Uuid,
        node: Uuid,
        probe: bool,
        day: Option<i32>,
    ) -> Result<(), String> {
        let changed = self.run("更正发送前登记", |db| {
            let key = params![bytes(&attempt), bytes(&node)];
            let count = match (probe, day) {
                (false, Some(day)) => db.execute(
                    "UPDATE attempts SET day=?3 WHERE id=?1 AND node=?2 AND completed=0 AND total IS NULL",
                    params![bytes(&attempt), bytes(&node), day],
                )?,
                (true, Some(day)) => db.execute(
                    "UPDATE probe_usage SET day=?3 WHERE id=?1 AND node=?2 AND total IS NULL",
                    params![bytes(&attempt), bytes(&node), day],
                )?,
                (false, None) => db.execute(
                    "DELETE FROM attempts WHERE id=?1 AND node=?2 AND completed=0 AND total IS NULL",
                    key,
                )?,
                (true, None) => db.execute(
                    "DELETE FROM probe_usage WHERE id=?1 AND node=?2 AND total IS NULL",
                    key,
                )?,
            };
            Ok(count)
        })?;
        if changed == 1 {
            Ok(())
        } else {
            Err("尝试未登记或已结算，无法更正发送日期".into())
        }
    }

    pub(super) fn settle(&self, attempt: Uuid, id: Uuid, tokens: Totals) -> Result<(), String> {
        let recorded = self.write_settlement(attempt, id, tokens).inspect_err(|_| {
            shared(&self.pending).save(attempt, id, tokens);
        })?;
        if !recorded {
            return Err("用量报告不属于该节点的已知尝试".to_owned());
        }
        shared(&self.pending).ack(attempt);
        Ok(())
    }

    fn retry_settlements(&self) {
        let mut pending = shared(&self.pending);
        // 每轮有界，失败的尝试移到队尾，不阻塞后续用量。
        for _ in 0..pending.entries.len().min(32) {
            pending.persist(0);
            let entry = &pending.entries[0];
            let attempt = entry.attempt;
            let result = self.write_settlement(attempt, entry.node, entry.totals);
            if matches!(result, Ok(true)) && pending.ack(attempt) {
                tracing::info!(event = "sharing_settlement_recovered", %attempt, "中心用量已按原尝试补记");
            } else {
                pending.entries.rotate_left(1);
                tracing::warn!(event = "sharing_settlement_pending", %attempt, "中心用量补记尚未完成，稍后再试");
                break;
            }
        }
    }

    fn write_settlement(&self, attempt: Uuid, id: Uuid, tokens: Totals) -> Result<bool, String> {
        self.center_write(attempt, "结算用量", |db| {
            let changed = db.execute(
                "UPDATE attempts SET input = ?3, output = ?4, total = ?5
                 WHERE id = ?1 AND node = ?2 AND output IS NULL",
                params![
                    bytes(&attempt),
                    bytes(&id),
                    tokens.input,
                    tokens.output,
                    tokens.total
                ],
            )?;
            if changed != 0 {
                // 已结束的尝试补到输出量后，生成速度才可计算。
                *shared(&self.metrics) = None;
                return Ok(true);
            }
            if db.query_row(
                "SELECT EXISTS(SELECT 1 FROM attempts WHERE id = ?1 AND node = ?2)",
                params![bytes(&attempt), bytes(&id)],
                |row| row.get(0),
            )? {
                return Ok(true);
            }
            // 节点离线后补报的探测用量只补结算到原探测，重复帧不累加。
            let changed = db.execute(
                "UPDATE probe_usage SET input = ?3, output = ?4, total = ?5
                 WHERE id = ?1 AND node = ?2 AND total IS NULL",
                params![
                    bytes(&attempt),
                    bytes(&id),
                    tokens.input,
                    tokens.output,
                    tokens.total
                ],
            )?;
            if changed != 0 {
                return Ok(true);
            }
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM probe_usage WHERE id = ?1 AND node = ?2)",
                params![bytes(&attempt), bytes(&id)],
                |row| row.get(0),
            )?)
        })
    }

    /// 独立保留恢复探测的实际用量，不计对外贡献、客户调用、缺失或性能样本。
    pub(super) fn probe(
        &self,
        attempt: Uuid,
        id: Uuid,
        day: i32,
        tokens: Option<Totals>,
    ) -> Result<(), String> {
        let write = |db: &mut Connection| {
            let changed = db.execute(
                "INSERT INTO probe_usage(id, node, day, input, output, total)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET input = excluded.input,
                    output = excluded.output, total = excluded.total
                 WHERE node = excluded.node AND total IS NULL AND excluded.total IS NOT NULL",
                params![
                    bytes(&attempt), bytes(&id), day,
                    tokens.map(|t| t.input), tokens.map(|t| t.output), tokens.map(|t| t.total)
                ],
            )?;
            if changed != 0 {
                return Ok(true);
            }
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM probe_usage WHERE id = ?1 AND node = ?2)",
                params![bytes(&attempt), bytes(&id)],
                |row| row.get(0),
            )?)
        };
        let accepted = if tokens.is_none() {
            self.run("登记恢复探测", write)?
        } else {
            self.center_write(attempt, "记录恢复探测用量", write)?
        };
        if accepted {
            Ok(())
        } else {
            Err("用量报告不属于该节点的已知探测".to_owned())
        }
    }

    pub(super) fn finish(&self, attempt: Uuid, id: Uuid, sample: Sample) -> Result<(), String> {
        self.center_write(attempt, "记录尝试结果", |db| {
            let succeeded = (!sample.cancelled).then_some(sample.success);
            let first_ms = sample.first_ms.filter(|_| !sample.cancelled);
            let speed_ms = (succeeded == Some(true) && sample.generation_ms > 0)
                .then_some(sample.generation_ms);
            let changed = db.execute(
                "UPDATE attempts SET completed = 1, succeeded = ?3, first_ms = ?4, speed_ms = ?5
                 WHERE id = ?1 AND node = ?2 AND completed = 0",
                params![bytes(&attempt), bytes(&id), succeeded, first_ms, speed_ms],
            )?;
            if changed != 0 {
                *shared(&self.metrics) = None;
            }
            // 未命中说明该尝试从未写入成功，先前记录的失败标记不得被清除。
            Ok(changed != 0)
        })?;
        Ok(())
    }

    pub(super) fn snapshot(&self, today: i32) -> Result<Snapshot, String> {
        self.run("读取统计", |db| {
            let tx = db.transaction()?;
            let at = timestamp();
            let labels = node_labels(&tx)?;
            let [day, month, all] = ranges(today);
            let ranges = [
                read_range(&tx, day, &labels)?,
                read_range(&tx, month, &labels)?,
                read_range(&tx, all, &labels)?,
            ];
            tx.commit()?;
            Ok(Snapshot {
                since: self.since.clone(),
                at,
                incomplete: !shared(&self.center_failed).is_empty() || ranges[2].missing != 0,
                ranges,
            })
        })
    }

    pub(super) fn metrics(&self, today: i32) -> Result<Metrics, String> {
        self.run("读取性能", |db| {
            // 同一连接的 data_version 反映其他连接的提交；在聚合前取值，避免旧结果标上新版本。
            let data_version = db.query_row("PRAGMA main.data_version", [], |row| row.get(0))?;
            let mut cache = shared(&self.metrics);
            if let Some(entry) = cache.as_ref() {
                if entry.day == today && entry.data_version == data_version {
                    return Ok(entry.values.clone());
                }
            }
            let tx = db.transaction()?;
            let mut result = HashMap::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT id, success, first, speed FROM nodes LEFT JOIN (
                        SELECT node,
                            100.0 * SUM(succeeded) / NULLIF(SUM(ended), 0) AS success,
                            1.0 * SUM(first_ms) / NULLIF(SUM(first_count), 0) AS first,
                            1000.0 * SUM(speed_tokens) / NULLIF(SUM(speed_ms), 0) AS speed
                        FROM node_stats WHERE day BETWEEN ?1 AND ?2 GROUP BY node
                     ) ON nodes.id = node",
                )?;
                for (index, (from, to)) in ranges(today).into_iter().enumerate() {
                    let mut rows = stmt.query(params![from, to])?;
                    while let Some(row) = rows.next()? {
                        let id = node_id(row)?;
                        let success = row.get::<_, Option<f64>>(1)?;
                        let first = row.get::<_, Option<f64>>(2)?;
                        let speed = row.get::<_, Option<f64>>(3)?;
                        result
                            .entry(id)
                            .or_insert_with(|| std::array::from_fn(|_| empty_metric()))[index] =
                            Metric {
                                success: success
                                    .map_or_else(no_sample, |value| format!("{value:.1}%")),
                                first: first
                                    .map_or_else(no_sample, |value| format!("{value:.0} ms")),
                                speed: speed
                                    .map_or_else(no_sample, |value| format!("{value:.1} Token/s")),
                            };
                    }
                }
            }
            tx.commit()?;
            *cache = Some(CachedMetrics {
                day: today,
                data_version,
                values: result.clone(),
            });
            Ok(result)
        })
    }

    pub(super) fn today(&self, day: i32) -> Result<(u64, bool), String> {
        let failed = self.local_write_failed(day);
        self.run("读取本机共享用量", |db| {
            let (total, missing) = db
                .query_row(
                    "SELECT total, missing FROM local_day WHERE day = ?1",
                    [day],
                    |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
                )
                .optional()?
                .unwrap_or_default();
            Ok((total, missing != 0 || failed))
        })
    }

    fn run<T>(
        &self,
        action: &str,
        f: impl FnOnce(&mut Connection) -> Stored<T>,
    ) -> Result<T, String> {
        let mut db = self
            .db
            .lock()
            .map_err(|_| report(action, StorageError::Lock))?;
        f(&mut db).map_err(|error| report(action, error))
    }

    /// 共享写入：成功记录同一目标后清除失败标记，瞬时失败不会长期误报。
    /// 返回 Ok(false) 表示该报告不属于已知尝试，既不新增也不清除失败标记。
    fn center_write(
        &self,
        key: Uuid,
        action: &str,
        f: impl FnOnce(&mut Connection) -> Stored<bool>,
    ) -> Result<bool, String> {
        let result = self.run(action, f);
        match &result {
            Ok(true) => {
                shared(&self.center_failed).remove(&key);
            }
            Ok(false) => {}
            Err(_) => {
                shared(&self.center_failed).insert(key);
            }
        }
        result
    }

}

fn shared<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read_range(db: &Connection, (from, to): (i32, i32), labels: &[NodeLabel]) -> Stored<RangeData> {
    let missing = db.query_row(
        "SELECT COUNT(*) FROM attempts WHERE completed = 1 AND output IS NULL AND day BETWEEN ?1 AND ?2",
        params![from, to],
        |row| row.get(0),
    )?;
    let mut employees = Vec::new();
    // 已移出白名单的账号仍保留用量，并从历史拼写中取一个稳定的名称。
    let mut stmt = db.prepare(
        "SELECT COALESCE(allowed_accounts.account, usage.spelling), usage.input, usage.output, usage.total
         FROM (
             SELECT MIN(employee COLLATE BINARY) AS spelling,
                    SUM(input) AS input, SUM(output) AS output, SUM(total) AS total
             FROM employee_usage WHERE day BETWEEN ?1 AND ?2 GROUP BY employee COLLATE NOCASE
         ) AS usage
         LEFT JOIN allowed_accounts ON allowed_accounts.account = usage.spelling",
    )?;
    let mut rows = stmt.query(params![from, to])?;
    while let Some(row) = rows.next()? {
        employees.push(UsageRow {
            id: row.get(0)?,
            ip: String::new(),
            login: String::new(),
            tokens: totals(row, 1)?,
        });
    }
    sort_usage(&mut employees);
    let mut stmt = db.prepare(
        "SELECT node, SUM(input), SUM(output), SUM(total) FROM node_stats
         WHERE day BETWEEN ?1 AND ?2 AND total IS NOT NULL GROUP BY node ORDER BY node",
    )?;
    let mut rows = stmt.query(params![from, to])?;
    let mut summed = rows.next()?.map(node_totals).transpose()?;
    let mut nodes = Vec::with_capacity(labels.len());
    for label in labels {
        let tokens = if let Some((_, tokens)) = summed.filter(|(id, _)| *id == label.uuid) {
            summed = rows.next()?.map(node_totals).transpose()?;
            tokens
        } else {
            Totals::default()
        };
        nodes.push(UsageRow {
            id: label.id.clone(),
            ip: label.ip.clone(),
            login: label.login.clone(),
            tokens,
        });
    }
    sort_usage(&mut nodes);
    Ok(RangeData {
        missing,
        employees,
        nodes,
    })
}

fn node_labels(db: &Connection) -> Stored<Vec<NodeLabel>> {
    let mut stmt = db.prepare(
        "SELECT id, ip, COALESCE(login, '') FROM nodes
         LEFT JOIN node_logins ON node_logins.node = nodes.id ORDER BY id",
    )?;
    let mut rows = stmt.query([])?;
    let mut labels = Vec::new();
    while let Some(row) = rows.next()? {
        let uuid = node_id(row)?;
        labels.push(NodeLabel {
            uuid,
            id: uuid.simple().to_string(),
            ip: row.get(1)?,
            login: row.get(2)?,
        });
    }
    let common = |a: &str, b: &str| a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
    let mut previous = 0;
    for index in 0..labels.len() {
        let next = labels
            .get(index + 1)
            .map_or(0, |next| common(&labels[index].id, &next.id));
        labels[index].id.truncate((previous.max(next) + 1).max(8));
        previous = next;
    }
    Ok(labels)
}

fn node_id(row: &rusqlite::Row<'_>) -> Stored<Uuid> {
    let id = row.get::<_, [u8; 16]>(0)?;
    Ok(Uuid::from_bytes(id))
}

fn node_totals(row: &rusqlite::Row<'_>) -> Stored<(Uuid, Totals)> {
    Ok((node_id(row)?, totals(row, 1)?))
}

fn totals(row: &rusqlite::Row<'_>, offset: usize) -> Stored<Totals> {
    Ok(Totals {
        input: row.get(offset)?,
        output: row.get(offset + 1)?,
        total: row.get(offset + 2)?,
    })
}

fn ranges(today: i32) -> [(i32, i32); 3] {
    let month = today / 100 * 100;
    [
        (today, today),
        (month + 1, month + 31),
        (i32::MIN, i32::MAX),
    ]
}

fn bytes(id: &Uuid) -> &[u8] {
    id.as_bytes()
}

fn sort_usage(rows: &mut [UsageRow]) {
    rows.sort_unstable_by(|a, b| {
        b.tokens
            .total
            .cmp(&a.tokens.total)
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn timestamp() -> String {
    (Utc::now() + chrono::Duration::hours(8))
        .format("%Y-%m-%dT%H:%M:%S+08:00")
        .to_string()
}

fn no_sample() -> String {
    "—".to_owned()
}

fn empty_metric() -> Metric {
    Metric {
        success: no_sample(),
        first: no_sample(),
        speed: no_sample(),
    }
}

fn report(action: &str, error: StorageError) -> String {
    match error {
        StorageError::Sql(error) => {
            tracing::warn!(action, code = ?error.sqlite_error_code(), "共享用量账本访问失败");
        }
        StorageError::LegacyEmployee => tracing::warn!(action, "共享用量账本旧工号解密失败"),
        StorageError::Lock => tracing::warn!(action, "共享用量账本同步锁异常"),
    }
    format!("{action}失败，共享用量可能不完整")
}
