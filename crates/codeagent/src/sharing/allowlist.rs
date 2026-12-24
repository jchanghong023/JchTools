//! CS-11/19：中心本机直接写入同一账本，远端仅能查询账号。
use super::settings;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(test)]
mod tests;
mod xlsx;

const UNAVAILABLE: &str = "白名单存储不可用，请检查磁盘空间、目录权限或稍后重试。";
const INVALID: &str = "账号只能包含英文字母、数字和下划线。";
type Result<T> = std::result::Result<T, String>;

pub fn is_center() -> bool {
    settings::local_center_target().is_some()
}

pub fn require_center() -> Result<()> {
    check_center(is_center())
}

fn check_center(center: bool) -> Result<()> {
    if center {
        Ok(())
    } else {
        Err(format!(
            "当前电脑不是中心节点，仅中心节点（{}）可导入、添加或删除账号。",
            settings::target().0
        ))
    }
}

pub(super) fn valid(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn storage(error: rusqlite::Error) -> String {
    tracing::warn!(event = "codeagent_allowlist_storage_failed", %error, "白名单存储操作失败");
    UNAVAILABLE.into()
}

fn local() -> Result<Connection> {
    local_with(is_center(), settings::root)
}

fn local_with(center: bool, root: impl FnOnce() -> Result<PathBuf>) -> Result<Connection> {
    check_center(center)?;
    open_ledger(&root()?)
}

pub(super) fn open_ledger(root: &Path) -> Result<Connection> {
    // 不调用 Ledger::open，避免 GUI 把服务正在执行的请求标记为已结束。
    let db = Connection::open(root.join("sharing-usage.sqlite3")).map_err(storage)?;
    db.busy_timeout(Duration::from_secs(2)).map_err(storage)?;
    db.execute_batch(include_str!("allowlist.sql"))
        .map_err(storage)?;
    Ok(db)
}

pub(super) fn lookup(db: &Connection, name: &str) -> Result<Option<String>> {
    db.query_row(
        "SELECT account FROM allowed_accounts WHERE account = ?1",
        [name],
        |r| r.get(0),
    )
    .optional()
    .map_err(storage)
}

pub(super) fn list(db: &Connection) -> Result<Vec<String>> {
    let mut s = db
        .prepare("SELECT account FROM allowed_accounts ORDER BY account")
        .map_err(storage)?;
    let rows = s.query_map([], |r| r.get(0)).map_err(storage)?;
    rows.collect::<rusqlite::Result<_>>().map_err(storage)
}

/// 仅供中心本机的报表展示，远程白名单和节点消息仍只包含原账号。
pub fn local_names() -> Result<BTreeMap<String, String>> {
    let db = local()?;
    let mut statement = db.prepare(
        "SELECT lower(a.account), n.name FROM allowed_accounts a
         JOIN allowed_account_names n ON n.account = a.account",
    ).map_err(storage)?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(storage)?;
    rows.collect::<rusqlite::Result<_>>().map_err(storage)
}

pub fn person_label(account: &str, name: Option<&str>) -> Option<String> {
    let name = name?.trim();
    (!name.is_empty()).then(|| format!("{name}（{account}）"))
}

pub fn load() -> Result<Vec<String>> {
    load_from(is_center(), local, super::http::accounts)
}

fn load_from(
    center: bool,
    local: impl FnOnce() -> Result<Connection>,
    remote: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Vec<String>> {
    if center {
        list(&local()?)
    } else {
        remote()
    }
}

pub fn add(name: &str) -> Result<()> {
    add_to(&local()?, name)
}

fn add_to(db: &Connection, name: &str) -> Result<()> {
    let name = name.trim();
    if !valid(name) {
        return Err(INVALID.into());
    }
    if db
        .execute(
            "INSERT INTO allowed_accounts(account) VALUES (?1) ON CONFLICT DO NOTHING",
            [name],
        )
        .map_err(storage)?
        == 0
    {
        return Err("该账号已在白名单中。".into());
    }
    Ok(())
}

pub fn remove(name: &str) -> Result<()> {
    remove_from(&local()?, name)
}

fn remove_from(db: &Connection, name: &str) -> Result<()> {
    if db
        .execute("DELETE FROM allowed_accounts WHERE account = ?1", [name])
        .map_err(storage)?
        == 0
    {
        return Err("该账号已不存在，请刷新白名单。".into());
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    account: String,
    name: Option<String>,
}

fn entries(db: &Connection) -> Result<Vec<Entry>> {
    let mut query = db
        .prepare(
            "SELECT a.account, n.name FROM allowed_accounts a
             LEFT JOIN allowed_account_names n ON n.account = a.account
             ORDER BY a.account",
        )
        .map_err(storage)?;
    let rows = query
        .query_map([], |r| {
            Ok(Entry {
                account: r.get(0)?,
                name: r.get(1)?,
            })
        })
        .map_err(storage)?;
    rows.collect::<rusqlite::Result<_>>().map_err(storage)
}

pub struct Preview {
    current: Vec<Entry>,
    incoming: BTreeMap<String, Entry>,
    pub duplicates: usize,
    pub added: usize,
    pub removed: usize,
}

impl Preview {
    pub fn current_count(&self) -> usize {
        self.current.len()
    }
    pub fn unique_count(&self) -> usize {
        self.incoming.len()
    }

    fn build(current: Vec<Entry>, incoming_rows: Vec<Entry>) -> Result<Self> {
        use std::collections::btree_map::Entry::{Occupied, Vacant};
        let mut incoming = BTreeMap::<String, Entry>::new();
        let mut duplicates = 0;
        for mut row in incoming_rows {
            if !valid(&row.account) {
                return Err(INVALID.into());
            }
            match incoming.entry(row.account.to_ascii_lowercase()) {
                Vacant(slot) => {
                    slot.insert(row);
                }
                Occupied(mut slot) => {
                    duplicates += 1;
                    if row.name.is_none() {
                        row.name = slot.get_mut().name.take();
                    }
                    slot.insert(row);
                }
            }
        }
        if incoming.is_empty() {
            return Err("没有有效账号，原白名单未变更。".into());
        }
        let common = current
            .iter()
            .filter(|row| incoming.contains_key(&row.account.to_ascii_lowercase()))
            .count();
        let added = incoming.len() - common;
        let removed = current.len() - common;
        Ok(Self {
            current,
            incoming,
            duplicates,
            added,
            removed,
        })
    }

    pub fn apply(self, replace: bool) -> Result<()> {
        self.write(&mut local()?, replace)
    }

    fn write(self, db: &mut Connection, replace: bool) -> Result<()> {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        if entries(&tx)? != self.current {
            return Err("白名单已变更，请重新导入并核对预览。".into());
        }
        if replace {
            tx.execute("DELETE FROM allowed_accounts", [])
                .map_err(storage)?;
        }
        {
            let mut insert = tx
                .prepare("INSERT INTO allowed_accounts(account) VALUES (?1) ON CONFLICT DO NOTHING")
                .map_err(storage)?;
            let mut save_name = tx
                .prepare(
                    "INSERT INTO allowed_account_names(account, name) VALUES (?1, ?2)
                     ON CONFLICT(account) DO UPDATE SET name = excluded.name",
                )
                .map_err(storage)?;
            for row in self.incoming.values() {
                insert.execute([&row.account]).map_err(storage)?;
                if let Some(name) = &row.name {
                    save_name.execute([&row.account, name]).map_err(storage)?;
                }
            }
        }
        tx.commit().map_err(storage)
    }
}

pub fn preview(path: &Path) -> Result<Preview> {
    preview_from(path, require_center, local)
}

fn preview_from(
    path: &Path,
    require_center: impl FnOnce() -> Result<()>,
    local: impl FnOnce() -> Result<Connection>,
) -> Result<Preview> {
    require_center()?;
    let rows = xlsx::read(path)?;
    Preview::build(entries(&local()?)?, rows)
}
