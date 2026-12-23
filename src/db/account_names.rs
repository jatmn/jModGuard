//! Names from dashboard sign-ins, kept only for people on an access list.
//! Migration 0040 deletes a name with the last row that lists its person.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountName {
    pub username: String,
    pub display_name: Option<String>,
}

fn needs_save(conn: &impl SqlExecutor, user_id: i64, name: &AccountName) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM access_accounts WHERE user_id=?1)
            AND NOT EXISTS(SELECT 1 FROM account_names
                           WHERE user_id=?1 AND username=?2 AND display_name IS ?3)",
        params![
            user_id,
            name.username.as_str(),
            name.display_name.as_deref()
        ],
        |row| Ok(row.get(0)?),
    )
}

/// Whether this person is on an access list and `name` is not saved yet.
pub async fn account_name_needs_save(db: &Db, user_id: i64, name: AccountName) -> Result<bool> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let needed = needs_save(&tx, user_id, &name)?;
        tx.finish_read()?;
        Ok(needed)
    })
    .await
}

pub(super) async fn save_account_name(db: &Db, user_id: i64, name: AccountName) -> Result<bool> {
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        // Access may have ended since the API asked.
        if !needs_save(&tx, user_id, &name)? {
            tx.finish_read()?;
            return Ok(false);
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO account_names (user_id,username,display_name) VALUES (?1,?2,?3)
             ON CONFLICT(user_id) DO UPDATE SET
             username=excluded.username, display_name=excluded.display_name",
            params![user_id, name.username, name.display_name],
            1,
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

pub async fn saved_account_names(db: &Db) -> Result<Vec<(i64, AccountName)>> {
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let mut stmt = tx.prepare("SELECT user_id,username,display_name FROM account_names")?;
        let names = stmt
            .query_map((), |row| {
                let name = AccountName {
                    username: row.get(1)?,
                    display_name: row.get(2)?,
                };
                Ok((row.get(0)?, name))
            })?
            .collect::<std::result::Result<_, _>>()?;
        drop(stmt);
        tx.finish_read()?;
        Ok(names)
    })
    .await
}
