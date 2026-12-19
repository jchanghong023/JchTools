use rusqlite::{params, Transaction};

use super::{StorageError, Stored, SCHEMA};
use crate::codeagent::CheckResult;

pub(super) fn upgrade(
    tx: &Transaction<'_>,
    decrypt: impl Fn(&[u8]) -> Result<String, CheckResult>,
) -> Stored<()> {
    tx.execute_batch(include_str!("migrate_prepare.sql"))?;
    tx.execute_batch(SCHEMA)?;
    {
        let mut query = tx.prepare("SELECT id, protected_id FROM employees")?;
        let mut insert = tx.prepare("INSERT INTO migrated_employees VALUES (?1, ?2)")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let id = row
                .get_ref(0)?
                .as_blob()
                .map_err(|_| StorageError::LegacyEmployee)?;
            let ciphertext = row
                .get_ref(1)?
                .as_blob()
                .map_err(|_| StorageError::LegacyEmployee)?;
            let employee = decrypt(ciphertext).map_err(|_| StorageError::LegacyEmployee)?;
            insert.execute(params![id, employee])?;
        }
    }
    tx.execute_batch(include_str!("migrate.sql"))?;
    Ok(())
}
