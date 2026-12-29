//! The audience key (V3 Phase 51, concept section 4): the key a library's catalog for
//! people of other libraries is sealed under ([`super::catalog_sync::sync_audience`]),
//! held by everyone granted access.
//!
//! Generations are kept in `hub_audience_keys` (userdata v21): 32 random bytes each,
//! numbered from 1. The first is made at the first **Allow** ([`ensure_key`]); a grant
//! carries the current generation and one being sent ([`grant_keys`]).
//!
//! [`send_keys`] runs in the library's round after the access decisions: it writes a
//! message `audience_key` under the grant key, through the person's reply token, to
//! every granted person behind the newest generation (`hub_grants.audience_sent`).
//! The same step serves grants made before any key existed and **Change audience
//! key** ([`request_change`]): the round makes a generation `sending`, sends it to
//! every remaining grant, and only when all have it (or ended) makes it `current`
//! and retires the old one; the audience catalog is then sealed again under a new
//! catalog key. A library offline meanwhile does it at its next round: nothing on the
//! hub changes before. A `401` ends the grant (the person left, their account went,
//! the token expired); a network error waits for the next round. A person whose own hub
//! does not answer (V3 Phase 58) gets the key later and holds up nobody.
//!
//! The message's counter `n` is stored before the message goes out, so a crash never
//! sends two messages with one number. The client id is fixed (`audience`): a newer
//! generation overwrites the older one in the person's account (one record per grant).
//!
//! Never logged: the keys, tokens, addresses.

use rusqlite::{Connection, OptionalExtension, params};
use shelfgauge_core::access::{self as core, AudienceKey, Message, token_hash};

use super::HubClient;
use super::elsewhere;
use super::store::HubLibrary;
use super::sync::SyncError;
use crate::annotations::store::UserData;
use crate::hub::AccountId;
use crate::storage::StorageError;

/// The client id of the `audience_key` message in a person's account.
pub const MESSAGE_ID: &str = "audience";

/// Whether someone is granted access, or being granted (the audience catalog exists
/// only then).
pub fn has_grants(conn: &Connection) -> Result<bool, StorageError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM hub_grants WHERE state IN ('allowing', 'granted') LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether the admin sees the marks of the folders shown to other libraries: while
/// the library's card takes requests (*On request*) or someone has access.
pub fn marks_shown(conn: &Connection) -> Result<bool, StorageError> {
    let on_request = conn
        .query_row("SELECT mode FROM hub_card WHERE id = 1", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .is_some_and(|mode| mode == "on_request");
    Ok(on_request || has_grants(conn)?)
}

/// The current generation and its key, if one was made.
pub fn current_key(conn: &Connection) -> Result<Option<(u32, [u8; 32])>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT key_id, key FROM hub_audience_keys WHERE state = 'current'",
            [],
            |r| Ok((r.get::<_, u32>(0)?, r.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?
        .and_then(|(id, key)| Some((id, key.try_into().ok()?))))
}

/// The generations a new grant carries: the current one and one being sent.
pub fn grant_keys(conn: &Connection) -> Result<Vec<AudienceKey>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT key_id, key FROM hub_audience_keys WHERE state IN ('current', 'sending')
          ORDER BY key_id",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
    let mut keys = Vec::new();
    for row in rows {
        let (id, key) = row?;
        if let Ok(key) = <[u8; 32]>::try_from(key) {
            keys.push(AudienceKey::new(id, &key));
        }
    }
    Ok(keys)
}

/// The newest generation (current or being sent), 0 for none.
fn newest(conn: &Connection) -> Result<u32, StorageError> {
    Ok(conn.query_row(
        "SELECT coalesce(max(key_id), 0) FROM hub_audience_keys
          WHERE state IN ('current', 'sending')",
        [],
        |r| r.get(0),
    )?)
}

/// A fresh generation after every one made, in `state`.
fn make_key(conn: &Connection, state: &str, now: i64) -> Result<u32, SyncError> {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(super::ClientError::from)?;
    let id: u32 = conn.query_row(
        "SELECT coalesce(max(key_id), 0) + 1 FROM hub_audience_keys",
        [],
        |r| r.get(0),
    )?;
    conn.execute(
        "INSERT INTO hub_audience_keys (key_id, key, state, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![id, key.as_slice(), state, now],
    )?;
    Ok(id)
}

/// Makes the first generation unless one is current or being sent (at an **Allow**).
pub fn ensure_key(conn: &Connection, now: i64) -> Result<(), SyncError> {
    if newest(conn)? == 0 {
        make_key(conn, "current", now)?;
    }
    Ok(())
}

/// Records the admin's **Change audience key**: carried out in the next round.
pub fn request_change(conn: &Connection) -> Result<(), StorageError> {
    conn.execute("UPDATE hub_library SET audience_change = 1", [])?;
    Ok(())
}

/// Whether a change of the audience key waits or is under way (for the page).
pub fn change_pending(conn: &Connection) -> Result<bool, StorageError> {
    let asked: i64 = conn
        .query_row("SELECT audience_change FROM hub_library", [], |r| r.get(0))
        .optional()?
        .unwrap_or(0);
    let sending: i64 = conn.query_row(
        "SELECT count(*) FROM hub_audience_keys WHERE state = 'sending'",
        [],
        |r| r.get(0),
    )?;
    Ok(asked != 0 || sending > 0)
}

/// Whether [`send_keys`] has something to do.
pub fn has_work(conn: &Connection) -> Result<bool, StorageError> {
    let behind: i64 = conn.query_row(
        "SELECT count(*) FROM hub_grants
          WHERE state = 'granted'
            AND audience_sent < (SELECT coalesce(max(key_id), 0) FROM hub_audience_keys
                                  WHERE state IN ('current', 'sending'))",
        [],
        |r| r.get(0),
    )?;
    Ok(behind > 0 || change_pending(conn)?)
}

/// What [`send_keys`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sent {
    /// Messages `audience_key` written.
    pub sent: usize,
    /// Grants that ended (their reply token was gone).
    pub ended: usize,
    /// A new generation became current (the audience catalog is sealed again).
    pub changed: bool,
}

/// A granted person's row, as [`send_keys`] needs it.
struct Behind {
    account: String,
    /// The person's hub when it is another one.
    hub: Option<String>,
    grant_key: [u8; 32],
    read_token: String,
    reply_token: String,
    n: i64,
}

/// Carries out a waiting **Change audience key** and sends the newest generation to
/// every granted person behind it (see the module). Runs blocking HTTP; the database
/// is locked only between the calls.
pub fn send_keys(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    now: i64,
) -> Result<Sent, SyncError> {
    let mut sent = Sent::default();
    {
        let conn = userdata.lock();
        let asked: i64 = conn
            .query_row("SELECT audience_change FROM hub_library", [], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        if asked != 0 {
            let tx = conn.unchecked_transaction()?;
            let sending: i64 = tx.query_row(
                "SELECT count(*) FROM hub_audience_keys WHERE state = 'sending'",
                [],
                |r| r.get(0),
            )?;
            // Without a current key there is nothing to change (the first Allow
            // makes one).
            if sending == 0 && current_key(&tx)?.is_some() {
                make_key(&tx, "sending", now)?;
            }
            tx.execute("UPDATE hub_library SET audience_change = 0", [])?;
            tx.commit()?;
        }
    }
    let Some((newest_id, newest_key)) = ({
        let conn = userdata.lock();
        let id = newest(&conn)?;
        conn.query_row(
            "SELECT key FROM hub_audience_keys WHERE key_id = ?1",
            [id],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .optional()?
        .and_then(|k| <[u8; 32]>::try_from(k).ok())
        .map(|k| (id, k))
    }) else {
        return Ok(sent);
    };
    let behind: Vec<Behind> = {
        let conn = userdata.lock();
        let mut stmt = conn.prepare(
            "SELECT account, grant_key, read_token, reply_token, n, hub FROM hub_grants
              WHERE state = 'granted' AND audience_sent < ?1 ORDER BY account",
        )?;
        let rows = stmt.query_map([newest_id], |r| {
            let key: Vec<u8> = r.get(1)?;
            Ok(Behind {
                account: r.get(0)?,
                grant_key: key.try_into().unwrap_or([0; 32]),
                read_token: r.get(2)?,
                reply_token: r.get(3)?,
                n: r.get(4)?,
                hub: r.get(5)?,
            })
        })?;
        rows.collect::<Result<_, _>>()?
    };
    let key = AudienceKey::new(newest_id, &newest_key);
    let mut waiting = 0;
    for grant in &behind {
        let Ok(requester) = grant.account.parse::<AccountId>() else {
            continue;
        };
        let hub = grant.hub.as_deref();
        if elsewhere::waits(&userdata.lock(), hub, &grant.account, now)? {
            waiting += 1;
            continue;
        }
        // The number is kept first: never two messages with one number.
        let n = grant.n + 1;
        userdata.lock().execute(
            "UPDATE hub_grants SET n = ?2 WHERE account = ?1",
            params![grant.account, n],
        )?;
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).map_err(super::ClientError::from)?;
        let sealed = core::seal_message(
            &grant.grant_key,
            &elsewhere::bound(library, &requester, hub).ends(),
            &Message::audience_key(n as u64, now, &key),
            nonce,
        );
        match client.reply_write(&grant.reply_token, MESSAGE_ID, &sealed) {
            Ok(()) => {
                elsewhere::came_through(&userdata.lock(), hub, &grant.account)?;
                userdata.lock().execute(
                    "UPDATE hub_grants SET audience_sent = ?2 WHERE account = ?1",
                    params![grant.account, newest_id],
                )?;
                sent.sent += 1;
            }
            Err(e) if e.is_unauthorized() => {
                // The person left, their account went or the token expired: the
                // grant ends, as the reconciliation would end it.
                client.release_reply_tokens(&library.token, &[token_hash(&grant.reply_token)])?;
                client.delete_read_token(&library.token, &token_hash(&grant.read_token))?;
                userdata.lock().execute(
                    "DELETE FROM hub_grants WHERE account = ?1",
                    [&grant.account],
                )?;
                sent.ended += 1;
            }
            // Their hub does not answer: they get the key in a later round, and the
            // change does not wait for them.
            Err(e) if elsewhere::holds_up(hub, &e) => {
                elsewhere::failed(&userdata.lock(), hub, &grant.account, &e, now)?;
                waiting += 1;
            }
            Err(e) => return Err(e.into()),
        }
    }
    // A generation being sent becomes current once every granted person has it whose hub
    // answers.
    let conn = userdata.lock();
    let left: i64 = conn.query_row(
        "SELECT count(*) FROM hub_grants WHERE state = 'granted' AND audience_sent < ?1",
        [newest_id],
        |r| r.get(0),
    )?;
    let sending: bool = conn
        .query_row(
            "SELECT 1 FROM hub_audience_keys WHERE key_id = ?1 AND state = 'sending'",
            [newest_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if sending && left == waiting {
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE hub_audience_keys SET state = 'retired' WHERE state = 'current'",
            [],
        )?;
        tx.execute(
            "UPDATE hub_audience_keys SET state = 'current' WHERE key_id = ?1",
            [newest_id],
        )?;
        tx.commit()?;
        sent.changed = true;
        tracing::info!(
            generation = newest_id,
            "the audience key was changed; the catalog for other libraries is sealed again"
        );
    }
    if sent.sent > 0 || sent.ended > 0 {
        tracing::info!(
            sent = sent.sent,
            ended = sent.ended,
            "audience keys sent to the people with access"
        );
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_key_is_made_once_and_a_change_waits_for_the_round() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        assert_eq!(current_key(&conn).unwrap(), None);
        assert!(grant_keys(&conn).unwrap().is_empty());
        ensure_key(&conn, 5).unwrap();
        ensure_key(&conn, 6).unwrap();
        let (id, key) = current_key(&conn).unwrap().unwrap();
        assert_eq!(id, 1);
        assert_eq!(grant_keys(&conn).unwrap(), [AudienceKey::new(1, &key)]);
        assert!(!change_pending(&conn).unwrap());
        assert!(!has_work(&conn).unwrap());
    }
}
