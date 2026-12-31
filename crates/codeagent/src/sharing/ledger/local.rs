//! 本机额度按尝试结算。仅在账本写入失败时独立保存待补记项，不重放网关请求。
use super::{bytes, shared, Ledger, Totals};
use rusqlite::{params, Connection, ErrorCode, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Charge {
    day: i32,
    total: Option<u64>,
}

pub(super) struct Backlog {
    path: PathBuf,
    entries: HashMap<Uuid, Charge>,
    dirty: bool,
}

impl Backlog {
    pub(super) fn load(root: &Path) -> Result<Self, String> {
        let path = root.join("sharing-local-retry.json");
        let entries = match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).map_err(io::Error::from),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(HashMap::new()),
            Err(error) => Err(error),
        }
        .map_err(|error| {
            tracing::error!(event = "codeagent_local_retry_read_failed", path = %path.display(),
                kind = ?error.kind(), os_code = error.raw_os_error(), "无法恢复待补记用量，停止打开账本");
            "无法读取本机待补记用量".to_owned()
        })?;
        if !entries.is_empty() {
            tracing::info!(event = "codeagent_local_retry_loaded", count = entries.len(),
                path = %path.display(), "已恢复本机待补记用量");
        }
        Ok(Self { path, entries, dirty: false })
    }

    fn persist(&self) -> io::Result<()> {
        if self.entries.is_empty() {
            return match std::fs::remove_file(&self.path) {
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        let mut file = tempfile::NamedTempFile::new_in(self.path.parent().ok_or(ErrorKind::InvalidInput)?)?;
        serde_json::to_writer(&mut file, &self.entries)?;
        file.as_file().sync_all()?;
        file.persist(&self.path).map_err(|error| error.error)?;
        Ok(())
    }

    fn save(&mut self) {
        self.dirty = match self.persist() {
            Ok(()) => false,
            Err(error) => {
                tracing::error!(event = "codeagent_local_retry_save_failed", path = %self.path.display(),
                    count = self.entries.len(), kind = ?error.kind(), os_code = error.raw_os_error(),
                    "待补记文件更新失败，保留内存记录并稍后重试");
                true
            }
        };
    }
}

impl Ledger {
    pub(in crate::sharing) fn local(
        &self,
        attempt: Uuid,
        day: i32,
        tokens: Option<Totals>,
    ) -> Result<(), String> {
        let mut backlog = shared(&self.local_failed);
        let charge = Charge { day, total: tokens.map(|usage| usage.total) };
        let result = self.run("结算本机共享用量", |db| {
            commit_charge(db, attempt, charge)?;
            Ok(())
        });
        if result.is_err() {
            // 后续登记失败不能把已经收到的最终用量降回未知，也不能改记到另一天。
            let saved = backlog.entries.entry(attempt).or_insert(charge);
            saved.total = saved.total.or(charge.total);
            backlog.save();
            tracing::warn!(event = "codeagent_local_usage_failed", %attempt, day,
                settled = tokens.is_some(), "本机用量保存失败，暂停当日共享并等待补记");
        } else if tokens.is_some() && backlog.entries.remove(&attempt).is_some() {
            backlog.save();
            tracing::info!(event = "codeagent_local_usage_recovered", %attempt, day,
                remaining = backlog.entries.len(), "本机用量已按原尝试补记");
        }
        result
    }

    pub(in crate::sharing) fn local_write_failed(&self, day: i32) -> bool {
        shared(&self.local_failed).entries.values().any(|item| item.day == day)
    }

    pub(in crate::sharing) fn retry_local(&self, today: i32) {
        self.retry_settlements();
        let mut backlog = shared(&self.local_failed);
        // 当天只有登记、没有最终用量时不能以部分补记解除保护。跨日后仅登记缺失，不猜用量。
        let due = |item: &Charge| item.total.is_some() || item.day < today;
        let before = backlog.entries.len();
        let mut busy = false;
        backlog.entries.retain(|&attempt, item| {
            if busy || !due(item) {
                return true;
            }
            let result = self.run("补记本机共享用量", |db| {
                commit_charge(db, attempt, *item).inspect_err(|error| {
                    // 共享锁争用只等待一次；单条数据错误则不影响其他尝试或日期。
                    busy = matches!(
                        error.sqlite_error_code(),
                        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                    );
                })?;
                Ok(())
            });
            if result.is_err() {
                tracing::warn!(event = "codeagent_local_retry_failed", %attempt, day = item.day,
                    busy, "本机用量补记失败，保留原记录");
                return true;
            }
            tracing::info!(event = "codeagent_local_usage_recovered", %attempt, day = item.day,
                settled = item.total.is_some(), "本机用量自动补记完成");
            false
        });
        if backlog.dirty || backlog.entries.len() != before {
            backlog.save();
        }
    }
}

// 在同一事务内更新尝试和日汇总。提交后尚未来得及移除待补记文件就退出，重放也不重复扣费。
fn commit_charge(db: &mut Connection, attempt: Uuid, charge: Charge) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    store(&tx, attempt, charge)?;
    tx.commit()
}

fn store(db: &Connection, attempt: Uuid, charge: Charge) -> rusqlite::Result<()> {
    if let Some(total) = charge.total {
        let pending_day = db.query_row(
            "UPDATE local_attempts SET total = ?2 WHERE id = ?1 AND total IS NULL RETURNING day",
            params![bytes(&attempt), total],
            |row| row.get::<_, i32>(0),
        ).optional()?;
        if let Some(day) = pending_day {
            db.execute(
                "UPDATE local_day SET total = total + ?2, missing = missing - 1 WHERE day = ?1",
                params![day, total],
            )?;
            return Ok(());
        }
    }
    let changed = db.execute(
        "INSERT INTO local_attempts VALUES (?1, ?2, ?3) ON CONFLICT(id) DO NOTHING",
        params![bytes(&attempt), charge.day, charge.total],
    )?;
    if changed != 0 {
        db.execute(
            "INSERT INTO local_day VALUES (?1, ?2, ?3) ON CONFLICT(day) DO UPDATE SET
              total = total + excluded.total, missing = missing + excluded.missing",
            params![charge.day, charge.total.unwrap_or_default(), charge.total.is_none()],
        )?;
    }
    Ok(())
}
