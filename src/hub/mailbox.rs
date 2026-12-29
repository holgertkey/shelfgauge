//! Libraries' mailboxes, the sender stamp, reply and read tokens and blocks on the hub
//! (V3 Phase 49, concept section 4, decision 2; formats in
//! [`shelfgauge_core::mailbox`]).
//!
//! - A device of an account writes a sealed record into another library's mailbox
//!   ([`write`]); the hub stamps it with the device's account (the body names no
//!   sender) and keeps one record per `(library, record id)`, so a resend writes
//!   nothing twice. One open access request per sender and library; the mailbox's
//!   bytes are capped (`[lending] max_mailbox_bytes`) and counted in the hub's total,
//!   not in the library's quota. A record expires after `access_request_days`.
//! - The library pulls its mailbox by sequence number ([`pull`]) and deletes what it
//!   handled ([`delete`]); the sender withdraws its record ([`withdraw`]). Both leave a
//!   tombstone with a new sequence number, swept later.
//! - A reply token, given with a request, lets the library it was given to write
//!   `inbox` records into the requester's account ([`reply_write`]); the hub keeps its
//!   SHA-256 only: of the bearer text exactly as the writer sends it in
//!   `Authorization: Bearer`, which is what the requester registers as `reply`
//!   (base64url of the 32-byte hash). A suspended lending library writes nothing. The stored record id is derived from the token and the writer's id
//!   ([`inbox_id`]), so writers never overwrite each other and the account's library
//!   cannot tell which records came from the same lender.
//! - Only a library whose card says `on_request` and that is not in probation takes
//!   access requests (V3 Phase 50); the mode is kept with the card
//!   (`library_cards.mode`).
//! - The library lists the reply tokens given to it ([`given_tokens`]), keeps a
//!   grant's for `[lending] grant_reply_days` ([`keep_tokens`]) and gives up those it
//!   no longer needs ([`release_tokens`]): a decline, a block, a removed access, or a
//!   token it holds no grant for (its reconciliation).
//! - Read tokens are registered, listed and deleted by a library ([`add_read_token`],
//!   [`read_tokens`]); nothing is read through them before the audience catalog
//!   (Phase 51).
//! - A library blocks an account ([`block`]): its open records there go, its next
//!   write is refused.
//! - Between hubs (V3 Phase 58.1, [`super::remote`]) a record's sender may be a person of
//!   another hub ([`Writer::Elsewhere`], a row of `remote_accounts`), and a reply token
//!   has one end on another hub: the hub of the library it was given to holds it for a
//!   remote account, the account's own hub for a remote library.
//!
//! Never logged: tokens and their hashes, record ids, the sender and the target of a
//! record together.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::Sha256;

use super::config::HubConfig;
use super::mail::MailKey;
use super::store::{self, DAY, QuotaRules, RecordChange};
use super::{AccountId, HubError};

/// The hub's record kind of what a reply token writes into an account.
pub const INBOX_KIND: &str = "inbox";

/// The part of a mailbox the people of one other hub may fill: one in this many.
const PEER_SHARE: u64 = 4;

/// What a device writes into a library's mailbox.
#[derive(Debug, Clone)]
pub struct NewRecord {
    /// The library's public id.
    pub library: AccountId,
    /// The record's kind (one of [`shelfgauge_core::mailbox::KINDS`]).
    pub kind: String,
    /// The client-made record id.
    pub id: String,
    /// The sealed record.
    pub data: Vec<u8>,
    /// The SHA-256 of the reply token given with it.
    pub reply: Option<[u8; 32]>,
}

/// Who writes a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Writer {
    /// An account of this hub.
    Here {
        /// Its internal id.
        account: i64,
        /// Its library.
        library: i64,
    },
    /// A person of another hub.
    Elsewhere(Stamp),
}

/// A person of another hub as that hub stamped them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// Their hub (its number in `peers`).
    pub peer: i64,
    /// Their account's public id there.
    pub account: AccountId,
    /// Their library's public id there.
    pub library: AccountId,
    /// Their address there (`name.handle`).
    pub address: String,
    /// Their mail key now, with a letter (V3 Phase 58.2).
    pub mail: Option<MailKey>,
}

/// An account as the tables name it: a row of `accounts` or of `remote_accounts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Party {
    /// An account of this hub.
    Here(i64),
    /// A person of another hub.
    Elsewhere(i64),
}

impl Party {
    /// Its number in its table.
    pub fn id(self) -> i64 {
        match self {
            Self::Here(id) | Self::Elsewhere(id) => id,
        }
    }

    /// `here` for an account of this hub, else `elsewhere`: the column it stands in.
    pub fn pick(self, here: &'static str, elsewhere: &'static str) -> &'static str {
        match self {
            Self::Here(_) => here,
            Self::Elsewhere(_) => elsewhere,
        }
    }

    /// Its column in `mailbox`.
    fn sender(self) -> &'static str {
        self.pick("sender_account_id", "sender_remote")
    }

    /// Its column in `reply_tokens`.
    pub fn token(self) -> &'static str {
        self.pick("account_id", "remote_account")
    }

    /// Its column in `blocks`.
    pub fn blocked(self) -> &'static str {
        self.pick("blocked_account", "blocked_remote")
    }
}

/// The account `account` of the hub `peer` (its number), if something here refers to it.
pub fn remote_account(
    conn: &Connection,
    peer: i64,
    account: &AccountId,
) -> Result<Option<Party>, HubError> {
    Ok(conn
        .query_row(
            "SELECT id FROM remote_accounts WHERE peer_id = ?1 AND account = ?2",
            params![peer, account.as_bytes()],
            |r| r.get(0),
        )
        .optional()?
        .map(Party::Elsewhere))
}

/// Keeps who `stamp` names, with the library and address it says now.
pub fn note_remote(conn: &Connection, stamp: &Stamp, now: i64) -> Result<Party, HubError> {
    Ok(Party::Elsewhere(conn.query_row(
        "INSERT INTO remote_accounts (peer_id, account, library, address, seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (peer_id, account) DO UPDATE SET library = excluded.library,
           address = excluded.address, seen_at = excluded.seen_at
         RETURNING id",
        params![
            stamp.peer,
            stamp.account.as_bytes(),
            stamp.library.as_bytes(),
            stamp.address,
            now
        ],
        |r| r.get(0),
    )?))
}

/// Whether `library`'s software reads records of other hubs (V3 Phase 58.1): an older
/// one could not open them and would delete them, so none come to it.
pub fn takes_remote(conn: &Connection, library: i64) -> Result<bool, HubError> {
    Ok(conn
        .query_row(
            "SELECT takes_remote FROM libraries WHERE id = ?1",
            [library],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Notes that `library`'s software reads records of other hubs (written once).
pub fn mark_takes_remote(conn: &Connection, library: i64) -> Result<(), HubError> {
    if !takes_remote(conn, library)? {
        conn.execute(
            "UPDATE libraries SET takes_remote = 1 WHERE id = ?1",
            [library],
        )?;
    }
    Ok(())
}

/// A record written (or found written before).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    /// The library's internal id.
    pub library: i64,
    /// The record's sequence number in the mailbox.
    pub seq: i64,
    /// When it expires.
    pub expires_at: i64,
    /// Whether this write made it (not a resend of a record kept already).
    pub new: bool,
    /// Whether it was sent before and is no longer open (the library handled it, or its
    /// sender withdrew it): told to other hubs, whose people may send again after an
    /// answer that got lost.
    pub handled: bool,
}

/// The library `id` (public) as a target: its internal id; `NoSuchAddress` when there
/// is none or the operator suspended it (as the lookup answers).
fn target(conn: &Connection, id: &AccountId) -> Result<i64, HubError> {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, state FROM libraries WHERE public_id = ?1",
            [id.as_bytes()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match found {
        Some((library, state)) if state == "active" => Ok(library),
        _ => Err(HubError::NoSuchAddress),
    }
}

/// Whether `library` takes access requests at `now` (V3 Phase 50): its card says
/// `on_request` and it is not in probation (*strict for now*: a library in probation
/// counts as closed).
fn takes_requests(
    conn: &Connection,
    library: i64,
    config: &HubConfig,
    now: i64,
) -> Result<bool, HubError> {
    let mode: Option<String> = conn
        .query_row(
            "SELECT mode FROM library_cards WHERE library_id = ?1",
            [library],
            |r| r.get(0),
        )
        .optional()?;
    if mode.as_deref() != Some(shelfgauge_core::card::ON_REQUEST) {
        return Ok(false);
    }
    let standing = store::standing(conn, library, &config.libraries)?.ok_or(HubError::NotFound)?;
    Ok(!standing.in_probation(now))
}

/// Gives the next mailbox sequence number of `library`.
fn next_seq(tx: &Transaction<'_>, library: i64) -> Result<i64, HubError> {
    Ok(tx.query_row(
        "UPDATE libraries SET mailbox_seq = mailbox_seq + 1 WHERE id = ?1 RETURNING mailbox_seq",
        [library],
        |r| r.get(0),
    )?)
}

/// Whether `library` blocks `account`.
fn blocked(conn: &Connection, library: i64, account: Party) -> Result<bool, HubError> {
    let column = account.blocked();
    Ok(conn
        .query_row(
            &format!("SELECT 1 FROM blocks WHERE blocker_library = ?1 AND {column} = ?2"),
            params![library, account.id()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Writes `record` of `writer` into its library's mailbox at `now`, under `config`'s
/// `[lending]` and `[limits] max_total_bytes`. With `new_allowed` false (the sender's
/// day is used up) only a resend of a kept record is answered; a new one is
/// `RateLimited` (the caller gives the wait). What a sender's own hub checks
/// (probation) is not checked again for a person of another hub, whose hub holds at
/// most a quarter of a mailbox: it can invent people.
pub fn write(
    conn: &mut Connection,
    writer: &Writer,
    record: &NewRecord,
    new_allowed: bool,
    config: &HubConfig,
    now: i64,
) -> Result<Written, HubError> {
    let lending = &config.lending;
    let tx = conn.transaction()?;
    let library = target(&tx, &record.library)?;
    // Who it is, if known here before.
    let known = match writer {
        Writer::Here { library: own, .. } if *own == library => {
            return Err(HubError::OwnLibrary);
        }
        Writer::Here { account, .. } => Some(Party::Here(*account)),
        Writer::Elsewhere(_) if !takes_remote(&tx, library)? => return Err(HubError::Closed),
        Writer::Elsewhere(stamp) => remote_account(&tx, stamp.peer, &stamp.account)?,
    };
    let column = match writer {
        Writer::Here { .. } => "sender_account_id",
        Writer::Elsewhere(_) => "sender_remote",
    };
    let kept: Option<(Option<i64>, i64, bool, i64)> = tx
        .query_row(
            &format!(
                "SELECT {column}, seq, data IS NOT NULL, expires_at FROM mailbox
                 WHERE library_id = ?1 AND record_id = ?2"
            ),
            params![library, record.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    // A resend of a kept record writes nothing; anything else under the id (another
    // sender's, a tombstone) is not this sender's to write. What expired is swept
    // below first.
    if let Some((by, seq, live, expires_at)) = kept.filter(|k| k.3 > now) {
        let own = known.is_some_and(|k| by == Some(k.id()));
        if own && (live || matches!(writer, Writer::Elsewhere(_))) {
            return Ok(Written {
                library,
                seq,
                expires_at,
                new: false,
                handled: !live,
            });
        }
        return Err(HubError::RecordIdUsed);
    }
    if !new_allowed {
        return Err(HubError::RateLimited(std::time::Duration::ZERO));
    }
    if let Writer::Here { library, .. } = writer {
        check_probation(&tx, *library, config, now)?;
    }
    if let Some(known) = known
        && blocked(&tx, library, known)?
    {
        return Err(HubError::Blocked);
    }
    let keys = super::library_keys::current(&tx, library)?.ok_or(HubError::NoKeys)?;
    let key_id = shelfgauge_core::crypto::sealed_key_id(&record.data)
        .map_err(|_| HubError::BadRequest("not a sealed record"))?;
    if key_id != keys.generation {
        return Err(HubError::StaleKeys);
    }
    let book = record.kind == shelfgauge_core::mailbox::BOOK_REQUEST;
    // A letter (V3 Phase 53) reaches a library that takes requests (*strict for now*).
    let letter = record.kind == shelfgauge_core::mailbox::LETTER;
    if (record.kind == shelfgauge_core::mailbox::ACCESS_REQUEST || letter)
        && !takes_requests(&tx, library, config, now)?
    {
        return Err(HubError::Closed);
    }
    // Only to a library whose software reads letters (one that does not would delete
    // it unread), and with the writer's mail key now, kept with the letter.
    let sender_key = if letter {
        if !super::mail::reads_letters(&tx, library)? {
            return Err(HubError::Closed);
        }
        let key = match writer {
            Writer::Here { account, .. } => super::mail::key_of(&tx, *account)?,
            Writer::Elsewhere(stamp) => stamp.mail,
        };
        Some(key.ok_or(HubError::NoMailKey)?)
    } else {
        None
    };
    // A book request (V3 Phase 52) needs the hub to share books; whether the sender
    // was granted access is the library's to know (the hub checks tokens, not
    // memberships), so the hub counts per sender and library.
    if book && !lending.outsiders {
        return Err(HubError::SharingOff);
    }
    // What expired goes first: it holds no request open and no room.
    tx.execute(
        "DELETE FROM mailbox WHERE library_id = ?1 AND expires_at <= ?2",
        params![library, now],
    )?;
    let sender = match writer {
        Writer::Here { account, .. } => Party::Here(*account),
        Writer::Elsewhere(stamp) => note_remote(&tx, stamp, now)?,
    };
    if record.kind == shelfgauge_core::mailbox::ACCESS_REQUEST {
        let open = tx
            .query_row(
                &format!(
                    "SELECT 1 FROM mailbox WHERE library_id = ?1 AND {column} = ?2
                       AND kind = ?3 AND data IS NOT NULL"
                ),
                params![library, sender.id(), record.kind],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if open {
            return Err(HubError::RequestOpen);
        }
    }
    if book {
        let max = i64::from(lending.book_requests_per_day);
        let (today, oldest): (i64, Option<i64>) = tx.query_row(
            &format!(
                "SELECT count(*), min(created_at) FROM mailbox
                 WHERE library_id = ?1 AND {column} = ?2 AND kind = ?3 AND created_at > ?4"
            ),
            params![library, sender.id(), record.kind, now - DAY],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if today >= max {
            let wait = oldest.map_or(DAY, |at| (at + DAY - now).max(1));
            return Err(HubError::BookLimit(std::time::Duration::from_secs(
                wait as u64,
            )));
        }
        let open: i64 = tx.query_row(
            &format!(
                "SELECT count(*) FROM mailbox
                 WHERE library_id = ?1 AND {column} = ?2 AND kind = ?3 AND data IS NOT NULL"
            ),
            params![library, sender.id(), record.kind],
            |r| r.get(0),
        )?;
        if open >= max {
            return Err(HubError::RequestOpen);
        }
    }
    let held: i64 = tx.query_row(
        "SELECT coalesce(sum(length(data)), 0) FROM mailbox WHERE library_id = ?1",
        [library],
        |r| r.get(0),
    )?;
    if held as u64 + record.data.len() as u64 > lending.max_mailbox_bytes {
        return Err(HubError::MailboxFull);
    }
    if let Writer::Elsewhere(stamp) = writer {
        let of_hub: i64 = tx.query_row(
            "SELECT coalesce(sum(length(m.data)), 0) FROM mailbox m
             JOIN remote_accounts r ON r.id = m.sender_remote
             WHERE m.library_id = ?1 AND r.peer_id = ?2",
            params![library, stamp.peer],
            |r| r.get(0),
        )?;
        if of_hub as u64 + record.data.len() as u64 > lending.max_mailbox_bytes / PEER_SHARE {
            return Err(HubError::MailboxFull);
        }
    }
    let max_total = config.max_total_bytes();
    if max_total > 0 && store::total_bytes(&tx)? + record.data.len() as u64 > max_total {
        return Err(HubError::Full);
    }
    let days = if book {
        lending.book_request_days
    } else if letter {
        config.mail.library_reply_days
    } else {
        lending.access_request_days
    };
    let expires_at = now + i64::from(days) * DAY;
    let seq = next_seq(&tx, library)?;
    tx.execute(
        "INSERT INTO mailbox (library_id, record_id, kind, sender_account_id, sender_remote,
                              seq, data, created_at, expires_at, reply_hash,
                              sender_mail_generation, sender_mail_public)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (library_id, record_id) DO UPDATE SET
           kind = excluded.kind, sender_account_id = excluded.sender_account_id,
           sender_remote = excluded.sender_remote, seq = excluded.seq, data = excluded.data, created_at = excluded.created_at,
           expires_at = excluded.expires_at, reply_hash = excluded.reply_hash,
           sender_mail_generation = excluded.sender_mail_generation,
           sender_mail_public = excluded.sender_mail_public",
        params![
            library,
            record.id,
            record.kind,
            matches!(sender, Party::Here(_)).then_some(sender.id()),
            matches!(sender, Party::Elsewhere(_)).then_some(sender.id()),
            seq,
            record.data,
            now,
            expires_at,
            record.reply.as_ref().map(|h| h.as_slice()),
            sender_key.as_ref().map(|k| k.generation),
            sender_key.as_ref().map(|k| k.public.as_slice()),
        ],
    )?;
    if letter {
        super::mail::allow_reply(&tx, library, sender, &record.id, days, now)?;
    }
    if let Some(hash) = &record.reply {
        let added = tx.execute(
            &format!(
                "INSERT INTO reply_tokens (hash, {}, library_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (hash) DO NOTHING",
                sender.token()
            ),
            params![hash.as_slice(), sender.id(), library, now, expires_at],
        )?;
        if added == 0 {
            return Err(HubError::BadRequest("the reply token was used before"));
        }
    }
    tx.commit()?;
    Ok(Written {
        library,
        seq,
        expires_at,
        new: true,
        handled: false,
    })
}

/// Refuses for a `library` in probation at `now`, which writes nothing to others.
pub fn check_probation(
    conn: &Connection,
    library: i64,
    config: &HubConfig,
    now: i64,
) -> Result<(), HubError> {
    let standing = store::standing(conn, library, &config.libraries)?.ok_or(HubError::NotFound)?;
    if standing.in_probation(now) {
        return Err(HubError::Probation);
    }
    Ok(())
}

/// The sender of a mailbox record as the library reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    /// Their hub, when it is another one: the ids are that hub's.
    pub hub: Option<String>,
    /// The account's public id.
    pub account: AccountId,
    /// Its library's public id.
    pub library: AccountId,
    /// Its address now (`name.handle`; names change).
    pub address: String,
    /// Its mail key when it wrote, for a letter (V3 Phase 53): the library opens the
    /// letter with it and replies to it.
    pub mail: Option<(u32, [u8; 32])>,
}

/// A record of a mailbox as the library pulls it; a tombstone has no data and no
/// sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxRecord {
    /// The client-made id.
    pub id: String,
    /// The kind.
    pub kind: String,
    /// The sequence number.
    pub seq: i64,
    /// The sealed record (`None`: withdrawn or deleted).
    pub data: Option<Vec<u8>>,
    /// When it was written.
    pub created_at: i64,
    /// When it expires.
    pub expires_at: i64,
    /// Who wrote it (`None` for a tombstone).
    pub sender: Option<Sender>,
}

/// The records of `library`'s mailbox changed after `since`, in sequence order, at
/// most `limit` (expired ones left out); whether more follow; the mailbox's current
/// sequence number.
pub fn pull(
    conn: &Connection,
    library: i64,
    since: i64,
    limit: u32,
    now: i64,
) -> Result<(Vec<MailboxRecord>, bool, i64), HubError> {
    let mut stmt = conn.prepare_cached(
        "SELECT m.record_id, m.kind, m.seq, m.data, m.created_at, m.expires_at,
                coalesce(a.public_id, r.account), coalesce(l.public_id, r.library),
                coalesce(a.name || '.' || l.handle, r.address), p.name,
                m.sender_mail_generation, m.sender_mail_public
         FROM mailbox m
         LEFT JOIN accounts a ON a.id = m.sender_account_id
         LEFT JOIN libraries l ON l.id = a.library_id
         LEFT JOIN remote_accounts r ON r.id = m.sender_remote
         LEFT JOIN peers p ON p.id = r.peer_id
         WHERE m.library_id = ?1 AND m.seq > ?2 AND (m.data IS NULL OR m.expires_at > ?3)
         ORDER BY m.seq",
    )?;
    // No `LIMIT ?` (SQLite prepares such a statement again at every run): the first
    // `limit + 1` rows are taken below.
    let rows = stmt.query_map(params![library, since, now], |r| {
        let data: Option<Vec<u8>> = r.get(3)?;
        let sender = match data {
            Some(_) => {
                let generation: Option<u32> = r.get(10)?;
                let public: Option<Vec<u8>> = r.get(11)?;
                Some(Sender {
                    hub: r.get(9)?,
                    account: AccountId::new(r.get(6)?),
                    library: AccountId::new(r.get(7)?),
                    address: r.get(8)?,
                    mail: generation.zip(public.and_then(|p| p.try_into().ok())),
                })
            }
            None => None,
        };
        Ok(MailboxRecord {
            id: r.get(0)?,
            kind: r.get(1)?,
            seq: r.get(2)?,
            data,
            created_at: r.get(4)?,
            expires_at: r.get(5)?,
            sender,
        })
    })?;
    let mut records: Vec<MailboxRecord> =
        rows.take(limit as usize + 1).collect::<Result<_, _>>()?;
    let more = records.len() > limit as usize;
    records.truncate(limit as usize);
    let current: i64 = conn
        .prepare_cached("SELECT mailbox_seq FROM libraries WHERE id = ?1")?
        .query_row([library], |r| r.get(0))?;
    Ok((records, more, current))
}

/// The current sequence number of `library`'s mailbox.
pub fn current_seq(conn: &Connection, library: i64) -> Result<i64, HubError> {
    Ok(conn
        .prepare_cached("SELECT mailbox_seq FROM libraries WHERE id = ?1")?
        .query_row([library], |r| r.get(0))?)
}

/// Makes the live record `id` of `library` a tombstone with a new sequence number,
/// kept until `days` from `now`; whether there was one.
fn tombstone(
    tx: &Transaction<'_>,
    library: i64,
    id: &str,
    days: u32,
    now: i64,
) -> Result<bool, HubError> {
    let live = tx
        .query_row(
            "SELECT 1 FROM mailbox WHERE library_id = ?1 AND record_id = ?2 AND data IS NOT NULL",
            params![library, id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !live {
        return Ok(false);
    }
    let seq = next_seq(tx, library)?;
    tx.execute(
        "UPDATE mailbox SET data = NULL, seq = ?3, expires_at = ?4
         WHERE library_id = ?1 AND record_id = ?2",
        params![library, id, seq, now + i64::from(days) * DAY],
    )?;
    Ok(true)
}

/// Deletes the records `ids` of `library`'s mailbox that it handled (tombstones kept
/// `days`); how many there were.
pub fn delete(
    conn: &mut Connection,
    library: i64,
    ids: &[String],
    days: u32,
    now: i64,
) -> Result<usize, HubError> {
    let tx = conn.transaction()?;
    let mut deleted = 0;
    for id in ids {
        deleted += usize::from(tombstone(&tx, library, id, days, now)?);
    }
    tx.commit()?;
    Ok(deleted)
}

/// Withdraws the record `id` that the account `sender` wrote into the mailbox of the
/// library `library` (public id), with the reply token given with it; the library's
/// internal id if there was such a record.
pub fn withdraw(
    conn: &mut Connection,
    sender: i64,
    library: &AccountId,
    id: &str,
    days: u32,
    now: i64,
) -> Result<Option<i64>, HubError> {
    withdraw_of(conn, Party::Here(sender), library, id, days, now)
}

/// [`withdraw`] for the person `account` of the hub `peer`.
pub fn withdraw_remote(
    conn: &mut Connection,
    (peer, account): (i64, &AccountId),
    library: &AccountId,
    id: &str,
    days: u32,
    now: i64,
) -> Result<Option<i64>, HubError> {
    match remote_account(conn, peer, account)? {
        Some(sender) => withdraw_of(conn, sender, library, id, days, now),
        None => Ok(None),
    }
}

fn withdraw_of(
    conn: &mut Connection,
    sender: Party,
    library: &AccountId,
    id: &str,
    days: u32,
    now: i64,
) -> Result<Option<i64>, HubError> {
    let tx = conn.transaction()?;
    let Some(library) = tx
        .query_row(
            "SELECT id FROM libraries WHERE public_id = ?1",
            [library.as_bytes()],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let reply: Option<Option<Vec<u8>>> = tx
        .query_row(
            &format!(
                "SELECT reply_hash FROM mailbox
                 WHERE library_id = ?1 AND record_id = ?2 AND {} = ?3 AND data IS NOT NULL",
                sender.sender()
            ),
            params![library, id, sender.id()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(reply) = reply else {
        return Ok(None);
    };
    tombstone(&tx, library, id, days, now)?;
    if let Some(hash) = reply {
        tx.execute(
            &format!(
                "DELETE FROM reply_tokens WHERE hash = ?1 AND {} = ?2",
                sender.token()
            ),
            params![hash, sender.id()],
        )?;
    }
    tx.commit()?;
    Ok(Some(library))
}

/// What the daily sweep removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    /// Mailbox records and tombstones past their time.
    pub records: usize,
    /// Reply tokens past their time.
    pub reply_tokens: usize,
    /// People of other hubs nothing refers to any more.
    pub remote_accounts: usize,
}

/// Removes the mailbox records, tombstones and reply tokens past their time at `now`,
/// then the people of other hubs nothing refers to.
pub fn sweep(conn: &Connection, now: i64) -> Result<Swept, HubError> {
    Ok(Swept {
        records: conn.execute("DELETE FROM mailbox WHERE expires_at <= ?1", [now])?,
        reply_tokens: conn.execute("DELETE FROM reply_tokens WHERE expires_at <= ?1", [now])?,
        remote_accounts: conn.execute(
            "DELETE FROM remote_accounts WHERE id NOT IN (
               SELECT sender_remote FROM mailbox WHERE sender_remote IS NOT NULL
               UNION SELECT remote_account FROM reply_tokens WHERE remote_account IS NOT NULL
               UNION SELECT blocked_remote FROM blocks WHERE blocked_remote IS NOT NULL
               UNION SELECT allowed_account FROM mail_allow_elsewhere
               UNION SELECT sender_account FROM mail_allowances_elsewhere)",
            [],
        )?,
    })
}

/// A reply token of an account of this hub, found by its hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyToken {
    /// The SHA-256 of the token.
    pub hash: [u8; 32],
    /// The account it writes into.
    pub account: i64,
    /// That account's library.
    pub account_library: i64,
}

/// Where a reply token writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyTo {
    /// Into an account of this hub.
    Here(ReplyToken),
    /// Into an account of the hub named, which has the token too.
    Elsewhere(String),
}

/// Whether the token's `account` and its `library` take writes (their states).
fn check_account(account: &str, library: &str) -> Result<(), HubError> {
    match (account, library) {
        ("active", "active") => Ok(()),
        ("deleting", _) => Err(HubError::Deleting),
        _ => Err(HubError::Suspended),
    }
}

/// The reply token with the SHA-256 `hash`, valid at `now`, given to a library of this
/// hub: that library and where the token writes. `Unauthorized` when there is none
/// (unknown, revoked, expired), `Suspended` or `Deleting` when its account (or the
/// account's library) takes no writes, `Suspended` when the library it was given to is
/// suspended (it only reads, as everywhere).
pub fn reply_token(
    conn: &Connection,
    hash: &[u8; 32],
    now: i64,
) -> Result<(i64, ReplyTo), HubError> {
    let found = conn
        .query_row(
            "SELECT t.library_id, lender.state, a.id, a.library_id, a.state, l.state, p.name
             FROM reply_tokens t
             JOIN libraries lender ON lender.id = t.library_id
             LEFT JOIN accounts a ON a.id = t.account_id
             LEFT JOIN libraries l ON l.id = a.library_id
             LEFT JOIN remote_accounts r ON r.id = t.remote_account
             LEFT JOIN peers p ON p.id = r.peer_id
             WHERE t.hash = ?1 AND t.expires_at > ?2",
            params![hash.as_slice(), now],
            |r| {
                let lender = (r.get::<_, i64>(0)?, r.get::<_, String>(1)?);
                let to = match r.get::<_, Option<String>>(6)? {
                    Some(hub) => Err(hub),
                    None => Ok((
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    )),
                };
                Ok((lender, to))
            },
        )
        .optional()?;
    let Some(((lender, lender_state), to)) = found else {
        return Err(HubError::Unauthorized);
    };
    let to = match to {
        Err(hub) => ReplyTo::Elsewhere(hub),
        Ok((account, account_library, state, library_state)) => {
            check_account(&state, &library_state)?;
            ReplyTo::Here(ReplyToken {
                hash: *hash,
                account,
                account_library,
            })
        }
    };
    if lender_state != "active" {
        return Err(HubError::Suspended);
    }
    Ok((lender, to))
}

/// The reply token with the SHA-256 `hash`, valid at `now`, that an account of this hub
/// gave to the library `library` of the hub `peer`: only they use it. `TokenGone` when
/// there is none.
pub fn reply_token_of(
    conn: &Connection,
    hash: &[u8; 32],
    (peer, library): (i64, &AccountId),
    now: i64,
) -> Result<ReplyToken, HubError> {
    let found: Option<(i64, i64, String, String)> = conn
        .query_row(
            "SELECT a.id, a.library_id, a.state, l.state FROM reply_tokens t
             JOIN accounts a ON a.id = t.account_id
             JOIN libraries l ON l.id = a.library_id
             WHERE t.hash = ?1 AND t.library_peer = ?2 AND t.remote_library = ?3
               AND t.expires_at > ?4",
            params![hash.as_slice(), peer, library.as_bytes(), now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (account, account_library, state, library_state) = found.ok_or(HubError::TokenGone)?;
    check_account(&state, &library_state)?;
    Ok(ReplyToken {
        hash: *hash,
        account,
        account_library,
    })
}

/// Registers the reply token with the SHA-256 `hash` that `account` gives to the library
/// `library` of the hub `peer`, until `expires_at`. Whether it is new: the same token
/// given again to the same library is no error (the first answer may have been lost).
pub fn give_token(
    conn: &Connection,
    account: i64,
    (peer, library): (i64, &AccountId),
    hash: &[u8; 32],
    expires_at: i64,
    now: i64,
) -> Result<bool, HubError> {
    let new = conn.execute(
        "INSERT INTO reply_tokens (hash, account_id, library_peer, remote_library, created_at,
                                   expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (hash) DO NOTHING",
        params![
            hash.as_slice(),
            account,
            peer,
            library.as_bytes(),
            now,
            expires_at
        ],
    )? > 0;
    let own: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM reply_tokens WHERE hash = ?1 AND account_id = ?2
                          AND library_peer = ?3 AND remote_library = ?4)",
        params![hash.as_slice(), account, peer, library.as_bytes()],
        |r| r.get(0),
    )?;
    if !own {
        return Err(HubError::BadRequest("the reply token was used before"));
    }
    Ok(new)
}

/// The record id under which the writer's `id`, written with the reply token
/// `hash`, is kept in the account: base64url of HMAC-SHA256 keyed with the hub's
/// secret over the token's hash and the id. Stable (a resend overwrites its own
/// record), distinct per token, and telling the account's library nothing.
pub fn inbox_id(hub_key: &[u8], hash: &[u8; 32], id: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(hub_key).expect("HMAC takes any key");
    mac.update(b"shelfgauge inbox id v1\0");
    mac.update(hash);
    mac.update(id.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// Writes (or deletes, `data` `None`) the record `id` of `token` into its account as
/// an `inbox` record, at most `[lending] reply_records` live per token, within the
/// account's library's quota and the hub's total; the record's sequence number.
pub fn reply_write(
    conn: &mut Connection,
    token: &ReplyToken,
    id: &str,
    data: Option<Vec<u8>>,
    config: &HubConfig,
    now: i64,
) -> Result<Option<i64>, HubError> {
    let key = store::hub_key(conn)?;
    let stored = inbox_id(&key, &token.hash, id);
    let ours = conn
        .query_row(
            "SELECT 1 FROM reply_records WHERE token_hash = ?1 AND record_id = ?2",
            params![token.hash.as_slice(), stored],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if data.is_none() {
        let live = ours
            && conn
                .query_row(
                    "SELECT 1 FROM records WHERE account_id = ?1 AND kind = ?2
                       AND record_id = ?3 AND data IS NOT NULL",
                    params![token.account, INBOX_KIND, stored],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
        if !live {
            return Ok(None);
        }
    } else {
        let max = config.lending.reply_records;
        if max > 0 && !ours {
            let live: i64 = conn.query_row(
                "SELECT count(*) FROM reply_records rr
                 JOIN records r ON r.account_id = rr.account_id AND r.kind = ?2
                   AND r.record_id = rr.record_id
                 WHERE rr.token_hash = ?1 AND r.data IS NOT NULL",
                params![token.hash.as_slice(), INBOX_KIND],
                |r| r.get(0),
            )?;
            if live >= i64::from(max) {
                return Err(HubError::Quota("records of this reply token"));
            }
        }
    }
    let change = RecordChange {
        kind: INBOX_KIND.into(),
        id: stored.clone(),
        data,
        base: None,
    };
    let rules = QuotaRules::of(config);
    let seqs = store::push_records(
        conn,
        token.account_library,
        token.account,
        &[change],
        &rules,
        config.max_total_bytes(),
        now,
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO reply_records (token_hash, account_id, record_id)
         VALUES (?1, ?2, ?3)",
        params![token.hash.as_slice(), token.account, stored],
    )?;
    Ok(seqs.first().copied().flatten())
}

/// A reply token taken back or given up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    /// The SHA-256 of the token.
    pub hash: [u8; 32],
    /// The other hub that holds it too, which is to be told.
    pub hub: Option<String>,
}

/// Whether the reply token with the SHA-256 `hash` is one `account` gave.
pub fn gave_token(conn: &Connection, account: i64, hash: &[u8; 32]) -> Result<bool, HubError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM reply_tokens WHERE hash = ?1 AND account_id = ?2)",
        params![hash.as_slice(), account],
        |r| r.get(0),
    )?)
}

/// Keeps the reply token `hash` of `account` at least until `until`.
pub fn extend_token(
    conn: &Connection,
    account: i64,
    hash: &[u8; 32],
    until: i64,
) -> Result<(), HubError> {
    conn.execute(
        "UPDATE reply_tokens SET expires_at = max(expires_at, ?3)
         WHERE hash = ?1 AND account_id = ?2",
        params![hash.as_slice(), account, until],
    )?;
    Ok(())
}

/// Revokes the reply token with the SHA-256 `hash` of `account`, if it was one.
pub fn revoke(conn: &Connection, account: i64, hash: &[u8; 32]) -> Result<Option<Ended>, HubError> {
    let hub: Option<Option<String>> = conn
        .query_row(
            "DELETE FROM reply_tokens WHERE hash = ?1 AND account_id = ?2
             RETURNING (SELECT name FROM peers WHERE id = library_peer)",
            params![hash.as_slice(), account],
            |r| r.get(0),
        )
        .optional()?;
    Ok(hub.map(|hub| Ended { hash: *hash, hub }))
}

/// Ends the reply token with the SHA-256 `hash` that a person of the hub `peer` gave to a
/// library here: their hub says it is gone.
pub fn revoke_remote(conn: &Connection, peer: i64, hash: &[u8; 32]) -> Result<bool, HubError> {
    Ok(conn.execute(
        "DELETE FROM reply_tokens WHERE hash = ?1 AND remote_account IN
           (SELECT id FROM remote_accounts WHERE peer_id = ?2)",
        params![hash.as_slice(), peer],
    )? > 0)
}

/// A reply token given to a library, as the library lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GivenToken {
    /// The SHA-256 of the token.
    pub hash: [u8; 32],
    /// When it expires.
    pub expires_at: i64,
}

/// The reply tokens given to `library` that are valid at `now` (V3 Phase 50: the
/// library reconciles them with what it holds).
pub fn given_tokens(
    conn: &Connection,
    library: i64,
    now: i64,
) -> Result<Vec<GivenToken>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT hash, expires_at FROM reply_tokens
         WHERE library_id = ?1 AND expires_at > ?2 ORDER BY created_at, hash",
    )?;
    let rows = stmt.query_map(params![library, now], |r| {
        Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut tokens = Vec::new();
    for row in rows {
        let (hash, expires_at) = row?;
        if let Ok(hash) = <[u8; 32]>::try_from(hash) {
            tokens.push(GivenToken { hash, expires_at });
        }
    }
    Ok(tokens)
}

/// Keeps the reply tokens `hashes` that people of this hub gave to `library` until `now + days` (never
/// shortened): a grant's tokens live as long as the grant, renewed by the library
/// (`[lending] grant_reply_days`). The tokens kept, with their expiry; a hash that is
/// not one of `library`'s valid tokens is left out.
pub fn keep_tokens(
    conn: &mut Connection,
    library: i64,
    hashes: &[[u8; 32]],
    days: u32,
    now: i64,
) -> Result<Vec<GivenToken>, HubError> {
    let until = now + i64::from(days) * DAY;
    let tx = conn.transaction()?;
    let mut kept = Vec::new();
    for hash in hashes {
        let expires_at: Option<i64> = tx
            .query_row(
                "UPDATE reply_tokens SET expires_at = max(expires_at, ?3)
                 WHERE hash = ?1 AND library_id = ?2 AND remote_account IS NULL
                   AND expires_at > ?4
                 RETURNING expires_at",
                params![hash.as_slice(), library, until, now],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(expires_at) = expires_at {
            kept.push(GivenToken {
                hash: *hash,
                expires_at,
            });
        }
    }
    tx.commit()?;
    Ok(kept)
}

/// Of the reply tokens `hashes`, those valid at `now` that people of other hubs gave to
/// `library`, each with the hub that decides on it.
pub fn remote_tokens(
    conn: &Connection,
    library: i64,
    hashes: &[[u8; 32]],
    now: i64,
) -> Result<Vec<(String, GivenToken)>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT p.name, t.expires_at FROM reply_tokens t
         JOIN remote_accounts r ON r.id = t.remote_account
         JOIN peers p ON p.id = r.peer_id
         WHERE t.hash = ?1 AND t.library_id = ?2 AND t.expires_at > ?3",
    )?;
    let mut found = Vec::new();
    for hash in hashes {
        let row = stmt
            .query_row(params![hash.as_slice(), library, now], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if let Some((hub, expires_at)) = row {
            let hash = *hash;
            found.push((hub, GivenToken { hash, expires_at }));
        }
    }
    Ok(found)
}

/// Takes the word of the other hub on the tokens `asked` that its people gave to
/// `library`: those in `kept` last as long as it says, at most until `most`; the others
/// are gone there and go here. The tokens left.
pub fn confirm_tokens(
    conn: &mut Connection,
    library: i64,
    asked: &[GivenToken],
    kept: &[GivenToken],
    most: i64,
) -> Result<Vec<GivenToken>, HubError> {
    let tx = conn.transaction()?;
    let mut left = Vec::new();
    for GivenToken { hash, .. } in asked {
        let Some(token) = kept.iter().find(|k| k.hash == *hash) else {
            tx.execute(
                "DELETE FROM reply_tokens WHERE hash = ?1 AND library_id = ?2",
                params![hash.as_slice(), library],
            )?;
            continue;
        };
        let expires_at = token.expires_at.min(most);
        let changed = tx.execute(
            "UPDATE reply_tokens SET expires_at = ?3 WHERE hash = ?1 AND library_id = ?2",
            params![hash.as_slice(), library, expires_at],
        )?;
        if changed > 0 {
            let hash = *hash;
            left.push(GivenToken { hash, expires_at });
        }
    }
    tx.commit()?;
    Ok(left)
}

/// Keeps the reply tokens `hashes` that people of this hub gave to the library `library`
/// of the hub `peer`, as [`keep_tokens`] does for a library here.
pub fn keep_tokens_of(
    conn: &mut Connection,
    (peer, library): (i64, &AccountId),
    hashes: &[[u8; 32]],
    days: u32,
    now: i64,
) -> Result<Vec<GivenToken>, HubError> {
    let until = now + i64::from(days) * DAY;
    let tx = conn.transaction()?;
    let mut kept = Vec::new();
    for hash in hashes {
        let expires_at: Option<i64> = tx
            .query_row(
                "UPDATE reply_tokens SET expires_at = max(expires_at, ?4)
                 WHERE hash = ?1 AND library_peer = ?2 AND remote_library = ?3
                   AND expires_at > ?5
                 RETURNING expires_at",
                params![hash.as_slice(), peer, library.as_bytes(), until, now],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(expires_at) = expires_at {
            let hash = *hash;
            kept.push(GivenToken { hash, expires_at });
        }
    }
    tx.commit()?;
    Ok(kept)
}

/// Gives up the reply tokens `hashes` given to `library` (a decline, a block, a
/// removed access): those there were. What they wrote stays in the accounts.
pub fn release_tokens(
    conn: &mut Connection,
    library: i64,
    hashes: &[[u8; 32]],
) -> Result<Vec<Ended>, HubError> {
    let tx = conn.transaction()?;
    let mut released = Vec::new();
    for hash in hashes {
        let hub: Option<Option<String>> = tx
            .query_row(
                "DELETE FROM reply_tokens WHERE hash = ?1 AND library_id = ?2
                 RETURNING (SELECT p.name FROM remote_accounts r JOIN peers p ON p.id = r.peer_id
                            WHERE r.id = remote_account)",
                params![hash.as_slice(), library],
                |r| r.get(0),
            )
            .optional()?;
        released.extend(hub.map(|hub| Ended { hash: *hash, hub }));
    }
    tx.commit()?;
    Ok(released)
}

/// Gives up the reply tokens `hashes` that people of this hub gave to the library
/// `library` of the hub `peer`.
pub fn release_tokens_of(
    conn: &mut Connection,
    (peer, library): (i64, &AccountId),
    hashes: &[[u8; 32]],
) -> Result<(), HubError> {
    let tx = conn.transaction()?;
    for hash in hashes {
        tx.execute(
            "DELETE FROM reply_tokens WHERE hash = ?1 AND library_peer = ?2
               AND remote_library = ?3",
            params![hash.as_slice(), peer, library.as_bytes()],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The library a read token with the SHA-256 `hash` reads (V3 Phase 51): its internal
/// id. An unknown token (never registered, or deleted at **Remove access**) is
/// `Unauthorized`; a suspended library's or one being deleted is refused.
pub fn read_token(conn: &Connection, hash: &[u8; 32]) -> Result<i64, HubError> {
    let found: Option<(i64, String)> = conn
        .prepare_cached(
            "SELECT l.id, l.state FROM read_tokens t JOIN libraries l ON l.id = t.library_id
              WHERE t.hash = ?1",
        )?
        .query_row([hash.as_slice()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    match found {
        None => Err(HubError::Unauthorized),
        Some((library, state)) => match state.as_str() {
            "active" => Ok(library),
            "deleting" => Err(HubError::Deleting),
            _ => Err(HubError::Suspended),
        },
    }
}

/// The SHA-256 hashes of `library`'s read tokens.
pub fn read_tokens(conn: &Connection, library: i64) -> Result<Vec<[u8; 32]>, HubError> {
    let mut stmt = conn
        .prepare("SELECT hash FROM read_tokens WHERE library_id = ?1 ORDER BY created_at, hash")?;
    let rows = stmt.query_map([library], |r| r.get::<_, Vec<u8>>(0))?;
    let mut hashes = Vec::new();
    for row in rows {
        if let Ok(hash) = <[u8; 32]>::try_from(row?) {
            hashes.push(hash);
        }
    }
    Ok(hashes)
}

/// Registers the read token with the SHA-256 `hash` for `library`, at most
/// `max_grants` of them (0 = no limit); a hash registered already for it is no error.
pub fn add_read_token(
    conn: &Connection,
    library: i64,
    hash: &[u8; 32],
    max_grants: u32,
    now: i64,
) -> Result<(), HubError> {
    let owner: Option<i64> = conn
        .query_row(
            "SELECT library_id FROM read_tokens WHERE hash = ?1",
            [hash.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    match owner {
        Some(owner) if owner == library => return Ok(()),
        Some(_) => return Err(HubError::BadRequest("the read token was used before")),
        None => {}
    }
    if max_grants > 0 {
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM read_tokens WHERE library_id = ?1",
            [library],
            |r| r.get(0),
        )?;
        if count >= i64::from(max_grants) {
            return Err(HubError::Quota("read tokens"));
        }
    }
    conn.execute(
        "INSERT INTO read_tokens (hash, library_id, created_at) VALUES (?1, ?2, ?3)",
        params![hash.as_slice(), library, now],
    )?;
    Ok(())
}

/// Deletes `library`'s read token with the SHA-256 `hash`; whether it was one.
pub fn delete_read_token(
    conn: &Connection,
    library: i64,
    hash: &[u8; 32],
) -> Result<bool, HubError> {
    Ok(conn.execute(
        "DELETE FROM read_tokens WHERE hash = ?1 AND library_id = ?2",
        params![hash.as_slice(), library],
    )? > 0)
}

/// The internal id and library of the account `id` (public), anywhere on the hub.
fn account_anywhere(conn: &Connection, id: &AccountId) -> Result<(i64, i64), HubError> {
    conn.query_row(
        "SELECT id, library_id FROM accounts WHERE public_id = ?1",
        [id.as_bytes()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    .ok_or(HubError::NotFound)
}

/// The account `id` (public) of the hub `hub`, or of this one.
pub fn party(conn: &Connection, id: &AccountId, hub: Option<&str>) -> Result<Party, HubError> {
    let Some(hub) = hub else {
        return Ok(Party::Here(account_anywhere(conn, id)?.0));
    };
    let peer: Option<i64> = conn
        .query_row("SELECT id FROM peers WHERE name = ?1", [hub], |r| r.get(0))
        .optional()?;
    match peer {
        Some(peer) => remote_account(conn, peer, id)?.ok_or(HubError::NotFound),
        None => Err(HubError::NotFound),
    }
}

/// `library` blocks the account `account` (public id) of the hub `hub` (`None`: this
/// one), at most `max_blocks` (0 = no
/// limit): the account's open records in its mailbox become tombstones (kept `days`),
/// its next write is refused. Whether the block is new.
pub fn block(
    conn: &mut Connection,
    library: i64,
    account: &AccountId,
    hub: Option<&str>,
    max_blocks: u32,
    days: u32,
    now: i64,
) -> Result<bool, HubError> {
    let tx = conn.transaction()?;
    if hub.is_none() && account_anywhere(&tx, account)?.1 == library {
        return Err(HubError::BadRequest(
            "a library does not block its own accounts",
        ));
    }
    let account = party(&tx, account, hub)?;
    if blocked(&tx, library, account)? {
        return Ok(false);
    }
    if max_blocks > 0 {
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM blocks WHERE blocker_library = ?1",
            [library],
            |r| r.get(0),
        )?;
        if count >= i64::from(max_blocks) {
            return Err(HubError::Quota("blocks"));
        }
    }
    tx.execute(
        &format!(
            "INSERT INTO blocks (blocker_library, {}, created_at) VALUES (?1, ?2, ?3)",
            account.blocked()
        ),
        params![library, account.id(), now],
    )?;
    let open: Vec<String> = {
        let mut stmt = tx.prepare(&format!(
            "SELECT record_id FROM mailbox
             WHERE library_id = ?1 AND {} = ?2 AND data IS NOT NULL",
            account.sender()
        ))?;
        let rows = stmt.query_map(params![library, account.id()], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    for id in &open {
        tombstone(&tx, library, id, days, now)?;
    }
    tx.commit()?;
    Ok(true)
}

/// `library` no longer blocks the account `account` (public id) of the hub `hub` (`None`:
/// this one); whether it did.
pub fn unblock(
    conn: &Connection,
    library: i64,
    account: &AccountId,
    hub: Option<&str>,
) -> Result<bool, HubError> {
    let Ok(account) = party(conn, account, hub) else {
        return Ok(false);
    };
    Ok(conn.execute(
        &format!(
            "DELETE FROM blocks WHERE blocker_library = ?1 AND {} = ?2",
            account.blocked()
        ),
        params![library, account.id()],
    )? > 0)
}

/// An account a library blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    /// Its hub, when it is another one.
    pub hub: Option<String>,
    /// The account's public id.
    pub account: AccountId,
    /// Its address now (of another hub: when it was last heard of).
    pub address: String,
    /// Since when.
    pub created_at: i64,
}

/// The accounts `library` blocks, newest first.
pub fn blocks(conn: &Connection, library: i64) -> Result<Vec<Blocked>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT p.name, coalesce(a.public_id, r.account),
                coalesce(a.name || '.' || l.handle, r.address), b.created_at
         FROM blocks b
         LEFT JOIN accounts a ON a.id = b.blocked_account
         LEFT JOIN libraries l ON l.id = a.library_id
         LEFT JOIN remote_accounts r ON r.id = b.blocked_remote
         LEFT JOIN peers p ON p.id = r.peer_id
         WHERE b.blocker_library = ?1 ORDER BY b.created_at DESC, b.id DESC",
    )?;
    let rows = stmt.query_map([library], |r| {
        Ok(Blocked {
            hub: r.get(0)?,
            account: AccountId::new(r.get(1)?),
            address: r.get(2)?,
            created_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sweep_drops_only_people_of_other_hubs_nothing_refers_to() {
        let conn = store::open_in_memory();
        conn.execute_batch(
            "INSERT INTO libraries (id, public_id, handle, token_hash, created_at, last_seen_at)
               VALUES (1, zeroblob(16), 'smiths', x'02', 0, 0);
             INSERT INTO peers (id, name) VALUES (1, 'b.example');
             INSERT INTO remote_accounts (id, peer_id, account, library, address, seen_at)
               VALUES (1, 1, x'01', x'aa', 'a.far', 0), (2, 1, x'02', x'aa', 'b.far', 0),
                      (3, 1, x'03', x'aa', 'c.far', 0), (4, 1, x'04', x'aa', 'd.far', 0),
                      (5, 1, x'05', x'aa', 'e.far', 0), (6, 1, x'06', x'aa', 'f.far', 0),
                      (7, 1, x'07', x'aa', 'g.far', 0);
             INSERT INTO accounts (id, library_id, public_id, name, role, created_at, last_seen_at)
               VALUES (1, 1, x'03', 'olga', 'owner', 0, 0);
             INSERT INTO mail_allow_elsewhere (account_id, allowed_account, created_at)
               VALUES (1, 6, 0);
             INSERT INTO mail_allowances_elsewhere (library_id, sender_account, record_id, until)
               VALUES (1, 7, 'l', 50);
             INSERT INTO mailbox (library_id, record_id, kind, sender_remote, seq, created_at,
                                  expires_at)
               VALUES (1, 'a', 'access_request', 1, 1, 0, 50),
                      (1, 'd', 'access_request', 4, 2, 0, 10);
             INSERT INTO reply_tokens (hash, remote_account, library_id, created_at, expires_at)
               VALUES (x'01', 2, 1, 0, 50);
             INSERT INTO blocks (blocker_library, blocked_remote, created_at) VALUES (1, 3, 0);",
        )
        .unwrap();
        let swept = sweep(&conn, 10).unwrap();
        assert_eq!((swept.records, swept.remote_accounts), (1, 2));
        let left: i64 = conn
            .query_row(
                "SELECT group_concat(id, '') FROM remote_accounts",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(left, 12367);
        // The last one's number is not given again.
        let stamp = Stamp {
            peer: 1,
            account: AccountId::new([9; 16]),
            library: AccountId::new([8; 16]),
            address: "new.far".into(),
            mail: None,
        };
        assert_eq!(note_remote(&conn, &stamp, 10).unwrap(), Party::Elsewhere(8));
        assert_eq!(note_remote(&conn, &stamp, 11).unwrap(), Party::Elsewhere(8));
    }
}
