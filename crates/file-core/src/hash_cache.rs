//! 跨运行哈希缓存（合同 C-13）：状态目录级的共享 SQLite 库，按
//! （文件标识、大小、修改时间）记录已算出的整文件哈希，供后续运行的候选
//! 文件直接复用、不再重读内容。每次分析都会新建任务库，所以缓存独立于
//! 单个任务库、放在状态目录根，跨任务存活。
//!
//! 缓存只是分析加速：任何打开/读写故障都必须由调用方降级为「无缓存、
//! 全部重算」，`MUST NOT` 演变成任务失败；文件标识退化（无法区分不同
//! 文件）时禁用复用。判定依据仍是 C-02 的整文件哈希一致。
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

const RETENTION_SECONDS: i64 = 30 * 24 * 60 * 60;

pub struct HashCache {
    conn: Connection,
}

/// 仅接受平台实际生成的数值文件标识；零文件索引或格式无效时不能比较物理文件。
pub fn identity_is_degenerate(identity: &str) -> bool {
    let mut parts = identity.split(':');
    #[cfg(windows)]
    {
        !matches!(
            (parts.next(), parts.next(), parts.next(), parts.next()),
            (Some(volume), Some(high), Some(low), None)
                if volume.parse::<u32>().is_ok()
                    && matches!((high.parse::<u32>(), low.parse::<u32>()), (Ok(h), Ok(l)) if h != 0 || l != 0)
        )
    }
    #[cfg(unix)]
    {
        !matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some(device), Some(inode), None)
                if device.parse::<u64>().is_ok() && inode.parse::<u64>().is_ok_and(|n| n != 0)
        )
    }
}

impl HashCache {
    /// 打开（必要时创建）状态目录下的 hash-cache.sqlite3。失败由调用方降级。
    pub fn open(state_dir: &Path) -> Result<Self> {
        let span = jchtools_foundation::logging::operation_span("hash_cache", "open");
        let _entered = span.enter();
        let started = std::time::Instant::now();
        tracing::debug!(event = "hash_cache_open_started", "哈希缓存打开开始");
        let result = Self::open_inner(state_dir);
        let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
        match &result {
            Ok(_) => tracing::debug!(
                event = "hash_cache_open_completed",
                elapsed_ms,
                "哈希缓存已打开"
            ),
            Err(error) => {
                tracing::warn!(event = "hash_cache_open_failed", stage = "open_or_schema", sqlite_code = ?error.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code), elapsed_ms, fallback = "recompute", "哈希缓存不可用，交由调用者退化");
            }
        }
        result
    }

    fn open_inner(state_dir: &Path) -> Result<Self> {
        let conn =
            Connection::open(state_dir.join("hash-cache.sqlite3")).context("打开哈希缓存库失败")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS hash_cache(
                 identity TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
                 hash TEXT NOT NULL, updated INTEGER NOT NULL,
                 PRIMARY KEY(identity,size,mtime))",
        )?;
        if let Err(error) = Self::reclaim_expired(&conn) {
            // 清理不是打开缓存的前置条件；查找、写入仍各自报告真实失败阶段。
            tracing::warn!(event = "hash_cache_cleanup_failed", error_type = ?error.sqlite_error_code(), "哈希缓存清理未完成");
        }
        Ok(Self { conn })
    }

    fn reclaim_expired(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch("CREATE INDEX IF NOT EXISTS hash_cache_updated ON hash_cache(updated)")?;
        let cutoff = chrono::Utc::now().timestamp() - RETENTION_SECONDS;
        let expired: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM hash_cache WHERE updated < ?1)",
            [cutoff],
            |row| row.get(0),
        )?;
        if expired {
            // 回收可重算的行；不移动数据库或其活动 WAL，不触碰业务库。
            conn.execute("DELETE FROM hash_cache WHERE updated < ?1", [cutoff])?;
        }
        Ok(())
    }

    /// 查缓存哈希；键与 C-13 一致（文件标识、大小、修改时间三者必须全等）。
    pub fn lookup(&self, identity: &str, size: i64, mtime: i64) -> Result<Option<String>> {
        let started = std::time::Instant::now();
        tracing::debug!(
            component = "hash_cache",
            event = "hash_cache_lookup_started",
            "哈希缓存查询开始"
        );
        let result = self.lookup_inner(identity, size, mtime);
        let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
        match &result {
            Ok(value) => tracing::debug!(
                component = "hash_cache",
                event = "hash_cache_lookup_completed",
                hit = value.is_some(),
                elapsed_ms,
                "哈希缓存查询完成"
            ),
            Err(error) => {
                tracing::warn!(component = "hash_cache", event = "hash_cache_lookup_failed", stage = "lookup", sqlite_code = ?error.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code), fallback = "recompute", elapsed_ms, "哈希缓存查询失败");
            }
        }
        result
    }

    fn lookup_inner(&self, identity: &str, size: i64, mtime: i64) -> Result<Option<String>> {
        if identity_is_degenerate(identity) {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT hash FROM hash_cache WHERE identity=?1 AND size=?2 AND mtime=?3",
        )?;
        Ok(stmt
            .query_row(params![identity, size, mtime], |row| row.get(0))
            .optional()?)
    }

    /// 批量写入本次新算出的哈希；单事务保证短锁，updated 供后续清理策略使用。
    pub fn store(&self, entries: &[(String, i64, i64, String)]) -> Result<()> {
        let span = jchtools_foundation::logging::operation_span("hash_cache", "store");
        let _entered = span.enter();
        let started = std::time::Instant::now();
        tracing::debug!(
            event = "hash_cache_store_started",
            entries = entries.len(),
            "哈希缓存批量保存开始"
        );
        let result = self.store_inner(entries);
        let elapsed_ms = jchtools_foundation::logging::elapsed_ms(started);
        match &result {
            Ok(()) => tracing::debug!(
                event = "hash_cache_store_completed",
                entries = entries.len(),
                elapsed_ms,
                "哈希缓存批量保存完成"
            ),
            Err(error) => {
                tracing::warn!(event = "hash_cache_store_failed", stage = "transaction", sqlite_code = ?error.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code), elapsed_ms, "哈希缓存批量保存失败");
            }
        }
        result
    }

    fn store_inner(&self, entries: &[(String, i64, i64, String)]) -> Result<()> {
        let updated = chrono::Utc::now().timestamp();
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO hash_cache(identity,size,mtime,hash,updated) VALUES(?1,?2,?3,?4,?5) \
                 ON CONFLICT(identity,size,mtime) DO UPDATE SET hash=excluded.hash,updated=excluded.updated",
            )?;
            for (identity, size, mtime, hash) in entries {
                if identity_is_degenerate(identity) {
                    continue;
                }
                stmt.execute(params![identity, size, mtime, hash, updated])?;
            }
        }
        // 包括 COMMIT 失败在内的所有错误都由事务析构回滚，释放共享缓存写锁。
        tx.commit()?;
        Ok(())
    }
}

#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests {
    use super::{identity_is_degenerate, HashCache};

    const ID: &str = if cfg!(windows) { "123:4:567" } else { "123:567" };
    const NEXT_ID: &str = if cfg!(windows) { "123:4:568" } else { "123:568" };
    const ZERO_ID: &str = if cfg!(windows) { "123:0:0" } else { "123:0" };

    // 覆盖 C-13
    #[test]
    fn degenerate_identities_are_never_cacheable() {
        // 索引号恒为 0 的卷无法区分不同文件：复用会误判重复（C-13 禁用）。
        assert!(identity_is_degenerate(ZERO_ID));
        assert!(identity_is_degenerate("abc"));
        assert!(identity_is_degenerate(""));
        assert!(identity_is_degenerate("1:2:3:4"));
        assert!(identity_is_degenerate(if cfg!(windows) { "123:x:1" } else { "123:x" }));
        assert!(!identity_is_degenerate(ID));
    }

    #[test]
    fn store_omits_degenerate_identities() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let cache = HashCache::open(directory.path())?;
        cache.store(&[
            (ZERO_ID.into(), 1, 2, "degenerate".into()),
            (ID.into(), 1, 2, "reliable".into()),
        ])?;

        assert_eq!(cache.lookup(ZERO_ID, 1, 2)?, None);
        assert_eq!(cache.lookup(ID, 1, 2)?.as_deref(), Some("reliable"));
        Ok(())
    }

    #[test]
    fn reopening_reclaims_only_expired_entries_without_resetting_database() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let reader = HashCache::open(directory.path())?;
        reader.store(&[
            (ID.into(), 1, 2, "expired".into()),
            (NEXT_ID.into(), 1, 2, "recent".into()),
        ])?;
        reader.conn.execute("UPDATE hash_cache SET updated=0 WHERE identity=?1", [ID])?;
        reader.conn.execute_batch(
            "CREATE TABLE unknown_data (body TEXT);
             INSERT INTO unknown_data VALUES ('keep');",
        )?;
        let db = HashCache::open(directory.path())?;
        assert_eq!(reader.lookup(ID, 1, 2)?, None);
        assert_eq!(db.lookup(NEXT_ID, 1, 2)?.as_deref(), Some("recent"));
        let untouched: String = reader.conn.query_row(
            "SELECT body FROM unknown_data",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(untouched, "keep");
        Ok(())
    }

    // 覆盖 C-13：提交失败必须释放写事务，不能让缓存持续持锁或阻断后续保存。
    #[test]
    fn failed_commit_rolls_back_and_releases_cache_writer() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let cache = HashCache::open(directory.path())?;
        cache.conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE cache_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE cache_child(parent INTEGER REFERENCES cache_parent(id)
                 DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_cache_commit AFTER INSERT ON hash_cache
                 BEGIN INSERT INTO cache_child(parent) VALUES(1); END;",
        )?;
        assert!(cache.store(&[(ID.into(), 1, 2, "failed".into())]).is_err());
        assert!(
            cache.conn.is_autocommit(),
            "提交失败后必须回滚，不能保留缓存写锁"
        );
        assert_eq!(cache.lookup(ID, 1, 2)?, None);

        // 用另一连接证明失败事务未持续占有跨进程共用库的写锁。
        let writer = HashCache::open(directory.path())?;
        writer.conn.execute_batch("DROP TRIGGER fail_cache_commit")?;
        writer.store(&[(ID.into(), 1, 2, "recovered".into())])?;
        assert_eq!(cache.lookup(ID, 1, 2)?.as_deref(), Some("recovered"));
        cache.store(&[(NEXT_ID.into(), 1, 2, "next".into())])?;
        assert_eq!(writer.lookup(NEXT_ID, 1, 2)?.as_deref(), Some("next"));
        Ok(())
    }
}
