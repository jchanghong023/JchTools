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

fn storage(_: rusqlite::Error) -> String {
    UNAVAILABLE.into()
}

fn local() -> Result<Connection> {
    local_with(is_center(), settings::root)
}

fn local_with(center: bool, root: impl FnOnce() -> Result<PathBuf>) -> Result<Connection> {
    check_center(center)?;
    // 不调用 Ledger::open，避免 GUI 把服务正在执行的请求标记为已结束。
    let db = Connection::open(root()?.join("sharing-usage.sqlite3")).map_err(storage)?;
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

pub struct Preview {
    current: Vec<String>,
    incoming: BTreeMap<String, String>,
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

    fn build(current: Vec<String>, names: Vec<String>) -> Result<Self> {
        let mut incoming = BTreeMap::new();
        let mut duplicates = 0;
        for name in names {
            if !valid(&name) {
                return Err(INVALID.into());
            }
            if incoming.insert(name.to_ascii_lowercase(), name).is_some() {
                duplicates += 1;
            }
        }
        if incoming.is_empty() {
            return Err("没有有效账号，原白名单未变更。".into());
        }
        let common = current
            .iter()
            .filter(|s| incoming.contains_key(&s.to_ascii_lowercase()))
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
        if list(&tx)? != self.current {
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
            for name in self.incoming.values() {
                insert.execute([name]).map_err(storage)?;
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
    let names = xlsx::read(path)?;
    Preview::build(list(&local()?)?, names)
}
