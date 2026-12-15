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
//!
//! Never logged: tokens and their hashes, record ids, the sender and the target of a
//! record together.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::Sha256;

use super::config::HubConfig;
use super::store::{self, DAY, QuotaRules, RecordChange};
use super::{AccountId, HubError};

/// The hub's record kind of what a reply token writes into an account.
pub const INBOX_KIND: &str = "inbox";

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
    Ok(config.libraries.probation_days == 0 || !standing.in_probation(now))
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
fn blocked(conn: &Connection, library: i64, account: i64) -> Result<bool, HubError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM blocks WHERE blocker_library = ?1 AND blocked_account = ?2",
            params![library, account],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Writes `record` from `sender` (an account of `sender_library`) into its library's
/// mailbox at `now`, under `config`'s `[lending]` and `[limits] max_total_bytes`.
/// With `new_allowed` false (the sender's day is used up) only a resend of a kept
/// record is answered; a new one is `RateLimited` (the caller gives the wait).
pub fn write(
    conn: &mut Connection,
    sender: i64,
    sender_library: i64,
    record: &NewRecord,
    new_allowed: bool,
    config: &HubConfig,
    now: i64,
) -> Result<Written, HubError> {
    let lending = &config.lending;
    let tx = conn.transaction()?;
    let library = target(&tx, &record.library)?;
    if library == sender_library {
        return Err(HubError::OwnLibrary);
    }
    let kept: Option<(i64, i64, bool, i64)> = tx
        .query_row(
            "SELECT sender_account_id, seq, data IS NOT NULL, expires_at FROM mailbox
             WHERE library_id = ?1 AND record_id = ?2",
            params![library, record.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    // A resend of a kept record writes nothing; anything else under the id (another
    // sender's, a tombstone) is not this sender's to write. What expired is swept
    // below first.
    if let Some((by, seq, live, expires_at)) = kept.filter(|k| k.3 > now) {
        if by == sender && live {
            return Ok(Written {
                library,
                seq,
                expires_at,
                new: false,
            });
        }
        return Err(HubError::RecordIdUsed);
    }
    if !new_allowed {
        return Err(HubError::RateLimited(std::time::Duration::ZERO));
    }
    let probation_days = config.libraries.probation_days;
    let standing =
        store::standing(&tx, sender_library, &config.libraries)?.ok_or(HubError::NotFound)?;
    if probation_days > 0 && standing.in_probation(now) {
        return Err(HubError::Probation);
    }
    if blocked(&tx, library, sender)? {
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
        Some(super::mail::key_of(&tx, sender)?.ok_or(HubError::NoMailKey)?)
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
    if record.kind == shelfgauge_core::mailbox::ACCESS_REQUEST {
        let open = tx
            .query_row(
                "SELECT 1 FROM mailbox WHERE library_id = ?1 AND sender_account_id = ?2
                   AND kind = ?3 AND data IS NOT NULL",
                params![library, sender, record.kind],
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
            "SELECT count(*), min(created_at) FROM mailbox
             WHERE library_id = ?1 AND sender_account_id = ?2 AND kind = ?3
               AND created_at > ?4",
            params![library, sender, record.kind, now - DAY],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if today >= max {
            let wait = oldest.map_or(DAY, |at| (at + DAY - now).max(1));
            return Err(HubError::BookLimit(std::time::Duration::from_secs(
                wait as u64,
            )));
        }
        let open: i64 = tx.query_row(
            "SELECT count(*) FROM mailbox
             WHERE library_id = ?1 AND sender_account_id = ?2 AND kind = ?3
               AND data IS NOT NULL",
            params![library, sender, record.kind],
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
        "INSERT INTO mailbox (library_id, record_id, kind, sender_account_id, seq, data,
                              created_at, expires_at, reply_hash, sender_mail_generation,
                              sender_mail_public)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (library_id, record_id) DO UPDATE SET
           kind = excluded.kind, sender_account_id = excluded.sender_account_id,
           seq = excluded.seq, data = excluded.data, created_at = excluded.created_at,
           expires_at = excluded.expires_at, reply_hash = excluded.reply_hash,
           sender_mail_generation = excluded.sender_mail_generation,
           sender_mail_public = excluded.sender_mail_public",
        params![
            library,
            record.id,
            record.kind,
            sender,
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
            "INSERT OR IGNORE INTO reply_tokens (hash, account_id, library_id, created_at,
                                                 expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![hash.as_slice(), sender, library, now, expires_at],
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
    })
}

/// The sender of a mailbox record as the library reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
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
                a.public_id, l.public_id, a.name, l.handle, m.sender_mail_generation,
                m.sender_mail_public
         FROM mailbox m
         JOIN accounts a ON a.id = m.sender_account_id
         JOIN libraries l ON l.id = a.library_id
         WHERE m.library_id = ?1 AND m.seq > ?2 AND (m.data IS NULL OR m.expires_at > ?3)
         ORDER BY m.seq",
    )?;
    // No `LIMIT ?` (SQLite prepares such a statement again at every run): the first
    // `limit + 1` rows are taken below.
    let rows = stmt.query_map(params![library, since, now], |r| {
        let data: Option<Vec<u8>> = r.get(3)?;
        let sender = match data {
            Some(_) => {
                let (name, handle): (String, String) = (r.get(8)?, r.get(9)?);
                let generation: Option<u32> = r.get(10)?;
                let public: Option<Vec<u8>> = r.get(11)?;
                Some(Sender {
                    account: AccountId::new(r.get(6)?),
                    library: AccountId::new(r.get(7)?),
                    address: format!("{name}.{handle}"),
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

/// Withdraws the record `id` that `sender` wrote into the mailbox of the library
/// `library` (public id), with the reply token given with it; the library's internal
/// id if there was such a record.
pub fn withdraw(
    conn: &mut Connection,
    sender: i64,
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
            "SELECT reply_hash FROM mailbox
             WHERE library_id = ?1 AND record_id = ?2 AND sender_account_id = ?3
               AND data IS NOT NULL",
            params![library, id, sender],
            |r| r.get(0),
        )
        .optional()?;
    let Some(reply) = reply else {
        return Ok(None);
    };
    tombstone(&tx, library, id, days, now)?;
    if let Some(hash) = reply {
        tx.execute(
            "DELETE FROM reply_tokens WHERE hash = ?1 AND account_id = ?2",
            params![hash, sender],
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
}

/// Removes the mailbox records, tombstones and reply tokens past their time at `now`.
pub fn sweep(conn: &Connection, now: i64) -> Result<Swept, HubError> {
    Ok(Swept {
        records: conn.execute("DELETE FROM mailbox WHERE expires_at <= ?1", [now])?,
        reply_tokens: conn.execute("DELETE FROM reply_tokens WHERE expires_at <= ?1", [now])?,
    })
}

/// A reply token found by its hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyToken {
    /// The SHA-256 of the token.
    pub hash: [u8; 32],
    /// The account it writes into.
    pub account: i64,
    /// That account's library.
    pub account_library: i64,
    /// The library it was given to, which writes with it.
    pub lender: i64,
}

/// The reply token with the SHA-256 `hash`, valid at `now`; `Unauthorized` when there
/// is none (unknown, revoked, expired), `Suspended` or `Deleting` when its account (or
/// the account's library) takes no writes, `Suspended` when the library it was given
/// to is suspended (it only reads, as everywhere).
pub fn reply_token(conn: &Connection, hash: &[u8; 32], now: i64) -> Result<ReplyToken, HubError> {
    let found: Option<(i64, i64, String, String, String, i64)> = conn
        .query_row(
            "SELECT a.id, a.library_id, a.state, l.state, lender.state, t.library_id
             FROM reply_tokens t
             JOIN accounts a ON a.id = t.account_id
             JOIN libraries l ON l.id = a.library_id
             JOIN libraries lender ON lender.id = t.library_id
             WHERE t.hash = ?1 AND t.expires_at > ?2",
            params![hash.as_slice(), now],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((account, account_library, state, library_state, lender_state, lender)) = found else {
        return Err(HubError::Unauthorized);
    };
    match (
        state.as_str(),
        library_state.as_str(),
        lender_state.as_str(),
    ) {
        ("active", "active", "active") => Ok(ReplyToken {
            hash: *hash,
            account,
            account_library,
            lender,
        }),
        ("deleting", _, _) => Err(HubError::Deleting),
        _ => Err(HubError::Suspended),
    }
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

/// Revokes the reply token with the SHA-256 `hash` of `account`; whether it was one.
pub fn revoke(conn: &Connection, account: i64, hash: &[u8; 32]) -> Result<bool, HubError> {
    Ok(conn.execute(
        "DELETE FROM reply_tokens WHERE hash = ?1 AND account_id = ?2",
        params![hash.as_slice(), account],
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

/// Keeps the reply tokens `hashes` given to `library` until `now + days` (never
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
                 WHERE hash = ?1 AND library_id = ?2 AND expires_at > ?4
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

/// Gives up the reply tokens `hashes` given to `library` (a decline, a block, a
/// removed access); how many there were. What they wrote stays in the accounts.
pub fn release_tokens(
    conn: &mut Connection,
    library: i64,
    hashes: &[[u8; 32]],
) -> Result<usize, HubError> {
    let tx = conn.transaction()?;
    let mut released = 0;
    for hash in hashes {
        released += tx.execute(
            "DELETE FROM reply_tokens WHERE hash = ?1 AND library_id = ?2",
            params![hash.as_slice(), library],
        )?;
    }
    tx.commit()?;
    Ok(released)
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

/// `library` blocks the account `account` (public id), at most `max_blocks` (0 = no
/// limit): the account's open records in its mailbox become tombstones (kept `days`),
/// its next write is refused. Whether the block is new.
pub fn block(
    conn: &mut Connection,
    library: i64,
    account: &AccountId,
    max_blocks: u32,
    days: u32,
    now: i64,
) -> Result<bool, HubError> {
    let tx = conn.transaction()?;
    let (account, of) = account_anywhere(&tx, account)?;
    if of == library {
        return Err(HubError::BadRequest(
            "a library does not block its own accounts",
        ));
    }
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
        "INSERT INTO blocks (blocker_library, blocked_account, created_at) VALUES (?1, ?2, ?3)",
        params![library, account, now],
    )?;
    let open: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT record_id FROM mailbox
             WHERE library_id = ?1 AND sender_account_id = ?2 AND data IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![library, account], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    for id in &open {
        tombstone(&tx, library, id, days, now)?;
    }
    tx.commit()?;
    Ok(true)
}

/// `library` no longer blocks the account `account` (public id); whether it did.
pub fn unblock(conn: &Connection, library: i64, account: &AccountId) -> Result<bool, HubError> {
    let Ok((account, _)) = account_anywhere(conn, account) else {
        return Ok(false);
    };
    Ok(conn.execute(
        "DELETE FROM blocks WHERE blocker_library = ?1 AND blocked_account = ?2",
        params![library, account],
    )? > 0)
}

/// An account a library blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    /// The account's public id.
    pub account: AccountId,
    /// Its address now.
    pub address: String,
    /// Since when.
    pub created_at: i64,
}

/// The accounts `library` blocks, newest first.
pub fn blocks(conn: &Connection, library: i64) -> Result<Vec<Blocked>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT a.public_id, a.name, l.handle, b.created_at FROM blocks b
         JOIN accounts a ON a.id = b.blocked_account
         JOIN libraries l ON l.id = a.library_id
         WHERE b.blocker_library = ?1 ORDER BY b.created_at DESC, b.id DESC",
    )?;
    let rows = stmt.query_map([library], |r| {
        let (name, handle): (String, String) = (r.get(1)?, r.get(2)?);
        Ok(Blocked {
            account: AccountId::new(r.get(0)?),
            address: format!("{name}.{handle}"),
            created_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
