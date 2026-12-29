//! The library's mailbox on its hub (V3 Phase 49, concept section 4; the hub's side in
//! `src/hub/mailbox.rs`, formats in [`shelfgauge_core::mailbox`]): what people of
//! other libraries write to this library, sealed to its seal key; letters to the
//! library (V3 Phase 53) go to [`super::letters`].
//!
//! [`pull`] runs in the library's session after its own accounts' requests (Phase 45's
//! order): it pages through the mailbox after the last sequence number pulled, opens
//! each record with the key pair of the generation it names (current or retired) and
//! the context built from the hub's stamp, and keeps what opened in `hub_mailbox`. A
//! record that does not open (another context: copied under another sender; a
//! forgotten generation; junk) is deleted on the hub. Opened records stay on the hub
//! and here until handled (Phase 50), withdrawn by their sender or expired, so the
//! hub's one open request per sender keeps working.
//!
//! A sender of another hub (V3 Phase 58.1) is kept by their network id
//! ([`super::elsewhere`]).
//!
//! Never logged: record ids, senders, their addresses, the plaintexts.

use rusqlite::{Connection, params};
use shelfgauge_core::mailbox::{Envelope, open};

use super::HubClient;
use super::elsewhere;
use super::library_keys;
use super::store::HubLibrary;
use super::sync::SyncError;
use crate::annotations::store::UserData;
use crate::hub::AccountId;
use crate::storage::StorageError;

/// The last mailbox sequence number pulled.
pub fn mailbox_seq(conn: &Connection) -> Result<i64, StorageError> {
    Ok(conn
        .query_row("SELECT mailbox_seq FROM hub_library", [], |r| r.get(0))
        .unwrap_or(0))
}

/// A record of the mailbox this library opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    /// The sender's record id.
    pub record_id: String,
    /// The kind (`access_request`).
    pub kind: String,
    /// The sender's account, as the hub stamped it: the public id, or the network id of
    /// one of another hub.
    pub sender_account: AccountId,
    /// The sender's library, likewise.
    pub sender_library: AccountId,
    /// The sender's address at the pull (with the hub, when it is another one).
    pub sender_address: String,
    /// The sender's hub when it is another one, and their account's id there.
    pub elsewhere: Option<(String, AccountId)>,
    /// The key generation it was sealed to.
    pub generation: u32,
    /// The opened record.
    pub plain: Vec<u8>,
    /// When it was written.
    pub created_at: i64,
    /// When it expires on the hub.
    pub expires_at: i64,
}

/// The records kept that have not expired at `now`, oldest first. A record whose
/// sender's account was deleted goes from the hub without a tombstone: it stays here
/// until it expires.
pub fn kept(conn: &Connection, now: i64) -> Result<Vec<Kept>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT record_id, kind, sender_account, sender_library, sender_address, generation,
                plain, created_at, expires_at, hub, hub_account
         FROM hub_mailbox WHERE expires_at > ?1 ORDER BY created_at, record_id",
    )?;
    let id = |text: String| {
        text.parse::<AccountId>().map_err(|_| {
            rusqlite::Error::InvalidColumnType(0, "account id".into(), rusqlite::types::Type::Text)
        })
    };
    let rows = stmt.query_map([now], |r| {
        Ok(Kept {
            record_id: r.get(0)?,
            kind: r.get(1)?,
            sender_account: id(r.get(2)?)?,
            sender_library: id(r.get(3)?)?,
            sender_address: r.get(4)?,
            generation: r.get(5)?,
            plain: r.get(6)?,
            created_at: r.get(7)?,
            expires_at: r.get(8)?,
            elsewhere: elsewhere::of_row(r, 9)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What a [`pull`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pulled {
    /// Records opened and kept.
    pub opened: usize,
    /// Letters to the library taken out of the mailbox (V3 Phase 53).
    pub letters: usize,
    /// Records that did not open, deleted on the hub.
    pub refused: usize,
    /// Records gone (withdrawn, deleted, expired) and forgotten here.
    pub removed: usize,
}

/// One record of a page: kept, a letter (V3 Phase 53), refused (its id) or a
/// tombstone (its id).
enum Pulled1 {
    Kept(Kept),
    Letter(Box<super::letters::Opened>),
    Refused(String),
    Gone(String),
}

/// Opens `record` of `library`'s mailbox.
fn opened(
    conn: &Connection,
    library: &HubLibrary,
    record: super::MailboxRecord,
) -> Result<Pulled1, StorageError> {
    if record.data.is_none() || record.sender.is_none() {
        return Ok(Pulled1::Gone(record.id));
    }
    // A letter to the library (V3 Phase 53): sealed to its mail key, kept apart.
    if record.kind == shelfgauge_core::mailbox::LETTER {
        // Letters between hubs come with V3 Phase 58.2: never one kept under the id that
        // another hub gave.
        if record.sender.as_ref().is_some_and(|s| s.hub.is_some()) {
            return Ok(Pulled1::Refused(record.id));
        }
        return Ok(match super::letters::open_letter(conn, library, &record)? {
            Some(opened) => Pulled1::Letter(Box::new(opened)),
            None => Pulled1::Refused(record.id),
        });
    }
    let (Some(data), Some(sender)) = (record.data, record.sender) else {
        return Ok(Pulled1::Gone(record.id));
    };
    let Ok(generation) = shelfgauge_core::crypto::sealed_key_id(&data) else {
        return Ok(Pulled1::Refused(record.id));
    };
    let Some(pairs) = library_keys::by_generation(conn, generation)? else {
        return Ok(Pulled1::Refused(record.id));
    };
    let hub = sender.hub.as_deref();
    let account = elsewhere::key(hub, &sender.account);
    let bound = elsewhere::bound(library, &account, hub);
    let ends = bound.ends();
    let envelope = Envelope {
        kind: &record.kind,
        library: ends.library,
        sender: ends.requester,
        record_id: &record.id,
        between_hubs: ends.between_hubs,
    };
    match open(&pairs.seal, &envelope, &data) {
        Ok(plain) => Ok(Pulled1::Kept(Kept {
            record_id: record.id,
            kind: record.kind,
            sender_account: account,
            sender_library: elsewhere::key(hub, &sender.library),
            sender_address: match hub {
                Some(hub) => format!("{}@{hub}", sender.address),
                None => sender.address,
            },
            elsewhere: sender.hub.map(|hub| (hub, sender.account)),
            generation,
            plain,
            created_at: record.created_at,
            expires_at: record.expires_at,
        })),
        Err(_) => Ok(Pulled1::Refused(record.id)),
    }
}

/// Pulls the mailbox of `library` after the last sequence number pulled (see the
/// module); forgets kept records past their time at `now`. Runs blocking HTTP; the
/// database is locked only between the calls.
pub fn pull(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    now: i64,
) -> Result<Pulled, SyncError> {
    let mut done = Pulled::default();
    loop {
        let since = mailbox_seq(&userdata.lock())?;
        let page = client.mailbox(&library.token, since)?;
        let records = {
            let conn = userdata.lock();
            (page.records.into_iter())
                .map(|r| opened(&conn, library, r))
                .collect::<Result<Vec<_>, _>>()?
        };
        // Letters are kept here first, then taken off the hub with what did not open
        // (the hub's reply allowance stays).
        {
            let conn = userdata.lock();
            for record in &records {
                if let Pulled1::Letter(opened) = record {
                    super::letters::keep(&conn, opened)?;
                }
            }
        }
        let handled: Vec<String> = (records.iter())
            .filter_map(|r| match r {
                Pulled1::Refused(id) => Some(id.clone()),
                Pulled1::Letter(opened) => Some(opened.record_id.clone()),
                _ => None,
            })
            .collect();
        // Deleted on the hub before the cursor moves past them.
        if !handled.is_empty() {
            client.delete_mailbox(&library.token, &handled)?;
        }
        let conn = userdata.lock();
        let tx = conn.unchecked_transaction()?;
        for record in records {
            match record {
                Pulled1::Kept(k) => {
                    if let Some((hub, _)) = &k.elsewhere {
                        elsewhere::heard(&tx, hub)?;
                    }
                    tx.execute(
                        "INSERT OR REPLACE INTO hub_mailbox (record_id, kind, sender_account,
                           sender_library, sender_address, generation, plain, created_at,
                           expires_at, hub, hub_account)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        params![
                            k.record_id,
                            k.kind,
                            k.sender_account.to_string(),
                            k.sender_library.to_string(),
                            k.sender_address,
                            k.generation,
                            k.plain,
                            k.created_at,
                            k.expires_at,
                            k.elsewhere.as_ref().map(|(hub, _)| hub),
                            k.elsewhere.as_ref().map(|(_, id)| id.to_string()),
                        ],
                    )?;
                    done.opened += 1;
                }
                Pulled1::Refused(_) => done.refused += 1,
                Pulled1::Letter(_) => done.letters += 1,
                Pulled1::Gone(id) => {
                    done.removed +=
                        tx.execute("DELETE FROM hub_mailbox WHERE record_id = ?1", [id])?;
                }
            }
        }
        tx.execute("UPDATE hub_library SET mailbox_seq = ?1", [page.seq])?;
        tx.commit()?;
        if !page.more {
            break;
        }
    }
    done.removed += userdata
        .lock()
        .execute("DELETE FROM hub_mailbox WHERE expires_at <= ?1", [now])?;
    Ok(done)
}
