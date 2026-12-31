//! 独立于用量账本保存已发生的消耗；只重报用量，不重放上游调用。
use super::{bytes, report, Totals};
use rusqlite::{params, Connection};
use std::{collections::VecDeque, path::Path, time::Instant};
use uuid::Uuid;

pub(in crate::sharing) struct Entry {
    pub(in crate::sharing) attempt: Uuid,
    pub(super) node: Uuid,
    pub(in crate::sharing) totals: Totals,
    pub(in crate::sharing) sent: Option<(Uuid, Instant)>,
    durable: bool,
}

pub(in crate::sharing) struct Pending {
    db: Connection,
    remote: bool,
    dirty: bool,
    pub(in crate::sharing) entries: VecDeque<Entry>,
}

impl Pending {
    pub(in crate::sharing) fn open(root: &Path, remote: bool) -> Result<Self, String> {
        let path = root.join("sharing-pending.sqlite3");
        let result = Self::load(&path, remote).map_err(|error| report("恢复待结算用量", error.into()))?;
        if !result.entries.is_empty() {
            tracing::info!(event = "sharing_pending_loaded", remote, count = result.entries.len(),
                path = %path.display(), "恢复待结算用量");
        }
        Ok(result)
    }

    fn load(path: &Path, remote: bool) -> rusqlite::Result<Self> {
        Self::read(Connection::open(path)?, remote)
    }

    pub(in crate::sharing) fn read(db: Connection, remote: bool) -> rusqlite::Result<Self> {
        db.execute_batch(include_str!("pending.sql"))?;
        let entries = db.prepare("SELECT attempt,node,input,output,total FROM pending WHERE remote=?1 ORDER BY rowid")?
            .query_map([remote], |row| Ok(Entry {
                attempt: Uuid::from_bytes(row.get(0)?),
                node: Uuid::from_bytes(row.get(1)?),
                totals: Totals { input: row.get(2)?, output: row.get(3)?, total: row.get(4)? },
                sent: None,
                durable: true,
            }))?.collect::<rusqlite::Result<_>>()?;
        Ok(Self { db, remote, entries, dirty: false })
    }

    pub(in crate::sharing) fn save(&mut self, attempt: Uuid, node: Uuid, totals: Totals) {
        if self.entries.iter().any(|entry| entry.attempt == attempt) {
            return;
        }
        self.entries.push_back(Entry { attempt, node, totals, sent: None, durable: false });
        self.persist(self.entries.len() - 1);
    }

    pub(in crate::sharing) fn persist(&mut self, index: usize) {
        let db = &self.db;
        let entry = &mut self.entries[index];
        if entry.durable {
            return;
        }
        let usage = entry.totals;
        match db.execute("INSERT INTO pending VALUES (?1,?2,?3,?4,?5,?6)
                          ON CONFLICT(remote,attempt) DO NOTHING",
            params![self.remote, bytes(&entry.attempt), bytes(&entry.node), usage.input, usage.output, usage.total]) {
            Ok(_) => entry.durable = true,
            Err(error) => {
                self.dirty = true;
                tracing::error!(event = "sharing_pending_save_failed", remote = self.remote,
                    attempt = %entry.attempt, code = ?error.sqlite_error_code(), "待结算用量保存失败，保留内存记录并重试");
            }
        }
    }

    pub(in crate::sharing) fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let mut recovered = 0;
        for index in 0..self.entries.len() {
            if !self.entries[index].durable {
                self.persist(index);
                recovered += usize::from(self.entries[index].durable);
            }
        }
        if recovered > 0 {
            tracing::info!(event = "sharing_pending_saved", remote = self.remote, recovered,
                remaining = self.dirty, "待结算用量已补写到磁盘，仍需等待确认");
        }
    }

    pub(in crate::sharing) fn ack(&mut self, attempt: Uuid) -> bool {
        let Some(index) = self.entries.iter().position(|entry| entry.attempt == attempt) else { return true };
        if let Err(error) = self.db.execute("DELETE FROM pending WHERE remote=?1 AND attempt=?2",
            params![self.remote, bytes(&attempt)]) {
            tracing::warn!(event = "sharing_pending_clear_failed", remote = self.remote,
                %attempt, code = ?error.sqlite_error_code(), "已确认用量清理失败，保留记录并重试");
            return false;
        }
        self.entries.remove(index);
        true
    }
}
