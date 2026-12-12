//! A library's recovery code on the hub (V3 Phase 48.1, concept section 3.7, S36).
//!
//! - **The vault:** the library seals what its hub data cannot be rebuilt from (its
//!   keys, its accounts' keys, its grants, …) under a key from its recovery code and
//!   keeps it here; the hub sees only its size, its revision and when it changed. The
//!   hub keeps the SHA-256 of the code's recovery login beside it. The first write and
//!   a new code carry the login; every write is compare-and-swap on `rev`.
//! - **A restore:** [`start`] with the handle and the recovery login opens a restore
//!   that is handed out ([`finish`]) only after `[libraries] recovery_delay_hours`;
//!   meanwhile the library holding the current token sees it and can [`cancel`] it.
//!   [`finish`] gives a new token (the old one stops working) and the vault. The
//!   library keeps its id, handle, accounts and keys.
//! - An unknown handle, a library without a vault and a wrong code are all
//!   [`HubError::InvalidLogin`], so the routes cannot tell which handles have a code.
//!
//! Every step is told to the library as a notice (`recovery_started`,
//! `recovery_cancelled`, `recovered`); none is an operator's action, so none goes to
//! the operator log.

use rusqlite::{Connection, OptionalExtension, params};

use super::operator::add_notice;
use super::store::{login_hash, same_hash};
use super::{AccountId, HubError, Secret};

/// The library's vault as the hub holds it, without its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VaultState {
    /// How many times it was written.
    pub(crate) rev: i64,
    /// Its size in bytes.
    pub(crate) size: u64,
    /// When it was written last.
    pub(crate) updated_at: i64,
}

/// A restore that waits for its delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pending {
    /// When it was started.
    pub(crate) started_at: i64,
    /// When the vault and a new token are handed out.
    pub(crate) ready_at: i64,
}

/// The vault of `library` and a restore of it that waits, if any.
pub(crate) fn state(
    conn: &Connection,
    library: i64,
) -> Result<(Option<VaultState>, Option<Pending>), HubError> {
    let vault = conn
        .prepare_cached(
            "SELECT rev, length(data), updated_at FROM library_vaults WHERE library_id = ?1",
        )?
        .query_row([library], |r| {
            Ok(VaultState {
                rev: r.get(0)?,
                size: r.get::<_, i64>(1)?.max(0) as u64,
                updated_at: r.get(2)?,
            })
        })
        .optional()?;
    let pending = conn
        .prepare_cached(
            "SELECT started_at, ready_at FROM library_recoveries WHERE library_id = ?1",
        )?
        .query_row([library], |r| {
            Ok(Pending {
                started_at: r.get(0)?,
                ready_at: r.get(1)?,
            })
        })
        .optional()?;
    Ok((vault, pending))
}

/// Writes the vault of `library` if it is still at revision `rev` (0: none yet);
/// `login_key` (the recovery login of a new code) is needed for the first vault and
/// replaces the code's hash, which also ends a restore that waits (it was started
/// with the old code). Returns the new revision; [`HubError::BundleChanged`] when the
/// vault moved on since `rev`, [`HubError::TooLarge`] above `max_bytes`.
pub(crate) fn put_vault(
    conn: &mut Connection,
    library: i64,
    data: &[u8],
    login_key: Option<&[u8]>,
    rev: i64,
    max_bytes: u64,
    now: i64,
) -> Result<i64, HubError> {
    if data.is_empty() {
        return Err(HubError::BadRequest("invalid vault"));
    }
    if data.len() as u64 > max_bytes {
        return Err(HubError::TooLarge);
    }
    let tx = conn.transaction()?;
    let current: Option<i64> = tx
        .query_row(
            "SELECT rev FROM library_vaults WHERE library_id = ?1",
            [library],
            |r| r.get(0),
        )
        .optional()?;
    if current.unwrap_or(0) != rev {
        return Err(HubError::BundleChanged);
    }
    let new_rev = rev + 1;
    match (current, login_key) {
        (None, None) => {
            return Err(HubError::BadRequest(
                "the first vault needs the recovery login",
            ));
        }
        (None, Some(key)) => {
            tx.execute(
                "INSERT INTO library_vaults (library_id, recovery_hash, data, rev, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![library, login_hash(key), data, new_rev, now],
            )?;
        }
        (Some(_), Some(key)) => {
            tx.execute(
                "UPDATE library_vaults SET recovery_hash = ?2, data = ?3, rev = ?4,
                   updated_at = ?5
                 WHERE library_id = ?1",
                params![library, login_hash(key), data, new_rev, now],
            )?;
            tx.execute(
                "DELETE FROM library_recoveries WHERE library_id = ?1",
                [library],
            )?;
        }
        (Some(_), None) => {
            tx.execute(
                "UPDATE library_vaults SET data = ?2, rev = ?3, updated_at = ?4
                 WHERE library_id = ?1",
                params![library, data, new_rev, now],
            )?;
        }
    }
    tx.commit()?;
    Ok(new_rev)
}

/// The library `handle` (normalized) whose vault opens with the recovery login
/// `login_key`; [`HubError::InvalidLogin`] for an unknown handle, a library without a
/// vault and a wrong code alike.
fn find(conn: &Connection, handle: &str, login_key: &[u8]) -> Result<i64, HubError> {
    let found: Option<(i64, Vec<u8>)> = conn
        .query_row(
            "SELECT l.id, v.recovery_hash
             FROM libraries l JOIN library_vaults v ON v.library_id = l.id
             WHERE l.handle = ?1",
            [handle],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match found {
        Some((library, stored)) if same_hash(&stored, &login_hash(login_key)) => Ok(library),
        _ => Err(HubError::InvalidLogin),
    }
}

/// Starts a restore of `handle` with its recovery login, handed out `delay` seconds
/// from `now`; a restore that waits already keeps its time (a second start does not
/// move it). Returns the library and when the restore is ready; a new one is told to
/// the library.
pub(crate) fn start(
    conn: &mut Connection,
    handle: &str,
    login_key: &[u8],
    delay: i64,
    now: i64,
) -> Result<(i64, i64), HubError> {
    let tx = conn.transaction()?;
    let library = find(&tx, handle, login_key)?;
    let ready_at = now + delay.max(0);
    let started = tx.execute(
        "INSERT OR IGNORE INTO library_recoveries (library_id, started_at, ready_at)
         VALUES (?1, ?2, ?3)",
        params![library, now, ready_at],
    )?;
    let ready_at: i64 = tx.query_row(
        "SELECT ready_at FROM library_recoveries WHERE library_id = ?1",
        [library],
        |r| r.get(0),
    )?;
    if started > 0 {
        add_notice(
            &tx,
            library,
            "recovery_started",
            None,
            &format!("ready_at={ready_at}"),
            "",
            now,
        )?;
    }
    tx.commit()?;
    Ok((library, ready_at))
}

/// Cancels the restore of `library` that waits (asked with its current token);
/// whether there was one.
pub(crate) fn cancel(conn: &Connection, library: i64, now: i64) -> Result<bool, HubError> {
    let cancelled = conn.execute(
        "DELETE FROM library_recoveries WHERE library_id = ?1",
        [library],
    )? > 0;
    if cancelled {
        add_notice(conn, library, "recovery_cancelled", None, "", "", now)?;
    }
    Ok(cancelled)
}

/// What a finished restore hands out.
#[derive(Debug)]
pub(crate) struct Restored {
    /// The library's internal id.
    pub(crate) library: i64,
    /// Its public id.
    pub(crate) public_id: AccountId,
    /// Its new token (the old one no longer works).
    pub(crate) token: Secret,
    /// The vault as the library sealed it.
    pub(crate) vault: Vec<u8>,
}

/// Finishes the restore of `handle` with its recovery login once its delay is over:
/// a new token replaces the old one and the vault is handed out.
/// [`HubError::RecoveryNotStarted`] without a restore that waits (none was started, or
/// the library cancelled it), [`HubError::RecoveryPending`] before its time.
pub(crate) fn finish(
    conn: &mut Connection,
    handle: &str,
    login_key: &[u8],
    now: i64,
) -> Result<Restored, HubError> {
    let tx = conn.transaction()?;
    let library = find(&tx, handle, login_key)?;
    let ready_at: Option<i64> = tx
        .query_row(
            "SELECT ready_at FROM library_recoveries WHERE library_id = ?1",
            [library],
            |r| r.get(0),
        )
        .optional()?;
    match ready_at {
        None => return Err(HubError::RecoveryNotStarted),
        Some(at) if at > now => return Err(HubError::RecoveryPending(at)),
        Some(_) => {}
    }
    let token = Secret::generate()?;
    tx.execute(
        "UPDATE libraries SET token_hash = ?2, last_seen_at = ?3 WHERE id = ?1",
        params![library, token.hash(), now],
    )?;
    tx.execute(
        "DELETE FROM library_recoveries WHERE library_id = ?1",
        [library],
    )?;
    let (public_id, vault): (Vec<u8>, Vec<u8>) = tx.query_row(
        "SELECT l.public_id, v.data FROM libraries l
         JOIN library_vaults v ON v.library_id = l.id WHERE l.id = ?1",
        [library],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let public_id = <[u8; 16]>::try_from(public_id)
        .map(AccountId::new)
        .map_err(|_| HubError::BadRequest("invalid id"))?;
    add_notice(&tx, library, "recovered", None, "", "", now)?;
    tx.commit()?;
    Ok(Restored {
        library,
        public_id,
        token,
        vault,
    })
}

/// Days after its time a restore that was never finished is dropped (it can be
/// started again).
pub(crate) const STALE_DAYS: i64 = 30;

/// Drops the restores that were ready `days` days ago or earlier and never finished;
/// how many.
pub(crate) fn sweep(conn: &Connection, days: i64, now: i64) -> Result<usize, HubError> {
    Ok(conn.execute(
        "DELETE FROM library_recoveries WHERE ready_at <= ?1",
        [now - days * super::store::DAY],
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::store;

    /// A library `handle` created at 1000, with its token.
    fn library(conn: &mut Connection, handle: &str) -> (i64, Secret) {
        let config = crate::hub::config::LibrariesConfig {
            registration: crate::hub::config::Registration::Open,
            registration_pow: 0,
            ..Default::default()
        };
        let created = store::create_library(
            conn,
            &config,
            store::Registrant::default(),
            handle,
            "admin",
            1000,
        )
        .unwrap();
        (created.library, created.token)
    }

    #[test]
    fn a_vault_is_written_compare_and_swap() {
        let mut conn = store::open_in_memory();
        let (lib, _) = library(&mut conn, "smiths");
        assert!(matches!(
            put_vault(&mut conn, lib, b"v1", None, 0, 1024, 10),
            Err(HubError::BadRequest(_))
        ));
        assert_eq!(
            put_vault(&mut conn, lib, b"v1", Some(b"login"), 0, 1024, 10).unwrap(),
            1
        );
        assert!(matches!(
            put_vault(&mut conn, lib, b"v2", None, 0, 1024, 11),
            Err(HubError::BundleChanged)
        ));
        assert_eq!(
            put_vault(&mut conn, lib, b"v2", None, 1, 1024, 11).unwrap(),
            2
        );
        assert!(matches!(
            put_vault(&mut conn, lib, &[0; 2000], None, 2, 1024, 12),
            Err(HubError::TooLarge)
        ));
        let (vault, pending) = state(&conn, lib).unwrap();
        assert_eq!(
            vault,
            Some(VaultState {
                rev: 2,
                size: 2,
                updated_at: 11
            })
        );
        assert_eq!(pending, None);
    }

    #[test]
    fn an_unknown_handle_and_a_wrong_code_answer_the_same() {
        let mut conn = store::open_in_memory();
        let (lib, _) = library(&mut conn, "smiths");
        library(&mut conn, "jones");
        put_vault(&mut conn, lib, b"v", Some(b"right"), 0, 1024, 0).unwrap();
        for (handle, key) in [
            ("smiths", &b"wrong"[..]),
            ("nobody", b"right"),
            // A library without a vault.
            ("jones", b"right"),
        ] {
            assert!(matches!(
                start(&mut conn, handle, key, 3600, 0),
                Err(HubError::InvalidLogin)
            ));
            assert!(matches!(
                finish(&mut conn, handle, key, 0),
                Err(HubError::InvalidLogin)
            ));
        }
    }

    #[test]
    fn a_restore_waits_for_its_delay_and_replaces_the_token() {
        let mut conn = store::open_in_memory();
        let (lib, old) = library(&mut conn, "smiths");
        put_vault(&mut conn, lib, b"sealed", Some(b"login"), 0, 1024, 0).unwrap();
        assert!(matches!(
            finish(&mut conn, "smiths", b"login", 100),
            Err(HubError::RecoveryNotStarted)
        ));
        assert_eq!(
            start(&mut conn, "smiths", b"login", 3600, 100).unwrap(),
            (lib, 3700)
        );
        // A second start keeps the time.
        assert_eq!(
            start(&mut conn, "smiths", b"login", 3600, 2000).unwrap(),
            (lib, 3700)
        );
        assert!(matches!(
            finish(&mut conn, "smiths", b"login", 3699),
            Err(HubError::RecoveryPending(3700))
        ));
        let restored = finish(&mut conn, "smiths", b"login", 3700).unwrap();
        assert_eq!(restored.library, lib);
        assert_eq!(restored.vault, b"sealed");
        assert!(store::authenticate(&conn, &old, 3700).unwrap().is_none());
        assert!(matches!(
            store::authenticate(&conn, &restored.token, 3700)
                .unwrap()
                .map(|a| a.auth),
            Some(store::Auth::Library(l)) if l == lib
        ));
        // Finished: nothing waits any more.
        assert_eq!(state(&conn, lib).unwrap().1, None);
        let kinds: Vec<_> = (crate::hub::operator::notices(&conn, lib).unwrap())
            .into_iter()
            .map(|n| n.kind)
            .collect();
        assert_eq!(kinds, ["recovery_started", "recovered"]);
    }

    #[test]
    fn the_library_cancels_and_a_new_code_ends_a_restore() {
        let mut conn = store::open_in_memory();
        let (lib, _) = library(&mut conn, "smiths");
        put_vault(&mut conn, lib, b"v", Some(b"login"), 0, 1024, 0).unwrap();
        start(&mut conn, "smiths", b"login", 0, 10).unwrap();
        assert!(cancel(&conn, lib, 11).unwrap());
        assert!(!cancel(&conn, lib, 12).unwrap());
        assert!(matches!(
            finish(&mut conn, "smiths", b"login", 20),
            Err(HubError::RecoveryNotStarted)
        ));
        start(&mut conn, "smiths", b"login", 0, 30).unwrap();
        put_vault(&mut conn, lib, b"v2", Some(b"new"), 1, 1024, 31).unwrap();
        assert_eq!(state(&conn, lib).unwrap().1, None);
        assert!(matches!(
            start(&mut conn, "smiths", b"login", 0, 32),
            Err(HubError::InvalidLogin)
        ));
        start(&mut conn, "smiths", b"new", 0, 33).unwrap();
        assert!(finish(&mut conn, "smiths", b"new", 33).is_ok());
    }

    #[test]
    fn a_library_under_restore_is_not_expired() {
        let mut conn = store::open_in_memory();
        let (lib, _) = library(&mut conn, "smiths");
        put_vault(&mut conn, lib, b"v", Some(b"login"), 0, 1024, 0).unwrap();
        start(&mut conn, "smiths", b"login", 3600, 0).unwrap();
        let later = 400 * store::DAY;
        assert!(
            store::expire_libraries(&mut conn, 30, later, 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(sweep(&conn, 30, later).unwrap(), 1);
        assert_eq!(
            store::expire_libraries(&mut conn, 30, later, 10)
                .unwrap()
                .libraries,
            [lib]
        );
    }
}
