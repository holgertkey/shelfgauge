//! The sealed backup of the members' personal records (V3 Phase 42, concept 3.2):
//! `backup.sqlite` beside `userdata.sqlite`, attached to its connection as `backup`.
//!
//! At every sync the library keeps each member's personal records (kind `p`) exactly
//! as they lie on the hub: opaque bytes under the member's personal key, which this
//! library never holds. If the hub loses them, `shelfgauge profiles restore-backup`
//! puts them back (`POST /api/library/accounts/{id}/restore`, accepted only into an
//! account that has none). On by default, with no setting: the space is the library's.
//! The records of a person who made this computer their device are not kept here:
//! their marks are in `userdata.sqlite` itself (V3 Phase 53.4).
//!
//! Rows are kept in the transaction of the pull that brought them, with the account's
//! cursor. The two files are separate databases in WAL mode, so a crash between their
//! commits can leave a record out of the backup until it changes again; nothing is
//! ever lost on the hub by it.

use rusqlite::{Connection, params};

use super::InRecord;
use crate::hub::AccountId;
use crate::storage::StorageError;

/// The file name of the backup, in the library's data folder.
pub const BACKUP_FILE: &str = "backup.sqlite";

/// The schema of the backup (`PRAGMA backup.user_version`).
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS backup.personal_records (
    account    BLOB    NOT NULL,
    id         TEXT    NOT NULL,
    data       BLOB    NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (account, id)
) STRICT;
PRAGMA backup.user_version = 1;
"#;

/// Attaches the backup at `path` (`:memory:` for an in-memory one) to `conn` as
/// `backup`, creating it if needed.
pub fn attach(conn: &Connection, path: &str) -> Result<(), StorageError> {
    conn.execute("ATTACH DATABASE ?1 AS backup", [path])?;
    if path != ":memory:" {
        conn.pragma_update(Some("backup"), "journal_mode", "WAL")?;
    }
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

/// Keeps a pulled personal record of a member's `account` as it is on the hub (a
/// deletion deletes it). Other kinds are ignored.
pub fn keep(conn: &Connection, account: &AccountId, record: &InRecord) -> Result<(), StorageError> {
    if record.kind != shelfgauge_core::keys::PERSONAL_KIND {
        return Ok(());
    }
    let account = account.as_bytes().as_slice();
    match &record.data {
        Some(data) => conn.execute(
            "INSERT INTO backup.personal_records (account, id, data, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (account, id) DO UPDATE SET
               data = excluded.data, updated_at = excluded.updated_at",
            params![account, record.id, data, record.updated_at],
        )?,
        None => conn.execute(
            "DELETE FROM backup.personal_records WHERE account = ?1 AND id = ?2",
            params![account, record.id],
        )?,
    };
    Ok(())
}

/// The kept records of `account`: `(id, data)` by id.
pub fn records(
    conn: &Connection,
    account: &AccountId,
) -> Result<Vec<(String, Vec<u8>)>, StorageError> {
    let mut stmt = conn
        .prepare("SELECT id, data FROM backup.personal_records WHERE account = ?1 ORDER BY id")?;
    let rows = stmt.query_map([account.as_bytes().as_slice()], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// How many records of `account` are kept.
pub fn count(conn: &Connection, account: &AccountId) -> Result<i64, StorageError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM backup.personal_records WHERE account = ?1",
        [account.as_bytes().as_slice()],
        |r| r.get(0),
    )?)
}

/// Forgets every kept record of `account` (it left, or was deleted).
pub fn forget(conn: &Connection, account: &AccountId) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM backup.personal_records WHERE account = ?1",
        [account.as_bytes().as_slice()],
    )?;
    Ok(())
}

/// Forgets the whole backup (the library left its hub).
pub fn forget_all(conn: &Connection) -> Result<(), StorageError> {
    conn.execute("DELETE FROM backup.personal_records", [])?;
    Ok(())
}

/// Why a restore did not happen.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    /// The profile has no account on the hub (or this computer is their device, and
    /// their marks are in `userdata.sqlite`, not here).
    #[error("this profile has no member account on the hub")]
    NoAccount,
    /// The backup holds nothing of the account.
    #[error("the backup holds no records of this account")]
    Empty,
    /// The hub refused or failed (`not_empty`: its devices wrote records already).
    #[error(transparent)]
    Client(#[from] super::ClientError),
    /// The user-data database failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// The most records in one restore call (the hub's limit).
const RESTORE_BATCH: usize = 500;

/// Puts the kept records of `profile`'s member account back on the hub, in batches;
/// answers how many. Runs blocking HTTP.
pub fn restore(
    userdata: &crate::annotations::store::UserData,
    client: &super::HubClient,
    profile: crate::profiles::ProfileId,
) -> Result<usize, RestoreError> {
    let (library, account, records) = {
        let conn = userdata.lock();
        let library = super::store::library(&conn)?.ok_or(RestoreError::NoAccount)?;
        let account = super::store::account(&conn, profile)?
            .filter(|a| a.on_hub() && !a.on_this_computer)
            .and_then(|a| a.account)
            .ok_or(RestoreError::NoAccount)?;
        let records = records(&conn, &account)?;
        (library, account, records)
    };
    if records.is_empty() {
        return Err(RestoreError::Empty);
    }
    let mut restored = 0;
    for batch in records.chunks(RESTORE_BATCH) {
        restored += client.restore_records(&library.token, &account, batch)?;
    }
    tracing::info!(
        profile = profile.0,
        count = restored,
        "personal records restored to the hub"
    );
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, data: Option<&[u8]>) -> InRecord {
        InRecord {
            kind: "p".into(),
            id: id.into(),
            data: data.map(<[u8]>::to_vec),
            updated_at: 5,
        }
    }

    #[test]
    fn records_are_kept_as_they_are_on_the_hub() {
        let conn = Connection::open_in_memory().unwrap();
        attach(&conn, ":memory:").unwrap();
        let olga = AccountId::new([1; 16]);
        let ivan = AccountId::new([2; 16]);
        keep(&conn, &olga, &record("a", Some(b"one"))).unwrap();
        keep(&conn, &olga, &record("b", Some(b"two"))).unwrap();
        keep(&conn, &olga, &record("a", Some(b"three"))).unwrap();
        keep(&conn, &ivan, &record("a", Some(b"four"))).unwrap();
        let mut other = record("c", Some(b"x"));
        other.kind = "profile".into();
        keep(&conn, &olga, &other).unwrap();
        // Nor what another library wrote with a reply token (V3 Phase 49).
        let mut inbox = record("d", Some(b"y"));
        inbox.kind = "inbox".into();
        keep(&conn, &olga, &inbox).unwrap();
        assert_eq!(
            records(&conn, &olga).unwrap(),
            [
                ("a".to_owned(), b"three".to_vec()),
                ("b".to_owned(), b"two".to_vec())
            ]
        );
        keep(&conn, &olga, &record("b", None)).unwrap();
        assert_eq!(count(&conn, &olga).unwrap(), 1);
        forget(&conn, &olga).unwrap();
        assert_eq!(count(&conn, &olga).unwrap(), 0);
        assert_eq!(count(&conn, &ivan).unwrap(), 1);
        forget_all(&conn).unwrap();
        assert_eq!(count(&conn, &ivan).unwrap(), 0);
    }
}
