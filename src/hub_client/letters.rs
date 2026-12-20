//! Letters to the library and its replies (V3 Phase 53, decision 17, S28; the hub's side
//! in `src/hub/mail.rs`, the format in [`shelfgauge_core::mail`]).
//!
//! A person of another library writes to the library's address; the letter lies in its
//! mailbox as kind `letter`, sealed to the library's mail key. [`mailbox::pull`] hands
//! each one to [`open_letter`] and keeps it in `hub_letters` (direction `in`), then
//! deletes it on the hub: the hub keeps the *reply allowance* apart, so the library may
//! still reply within `[mail] library_reply_days`.
//!
//! The admin replies on Dashboard → Letters ([`reply`]): the reply is recorded here
//! (direction `out`, `sent_at` `NULL`) and the library's next round sends it
//! ([`send_pending`]) from the library's address, sealed with its mail key to the key
//! the person's last letter came with, marked `by_person` (written by a person, not
//! automatic) and naming the letter it answers. There is no new letter from the
//! library's address (S28): only a reply to someone who wrote.
//!
//! Automatic letters (V3 Phase 55, [`super::auto_letters`]) wait in the same table with
//! their `event` and go out by the same rounds, after the admin's replies, marked `auto`
//! and answering no letter.
//!
//! The library's **Sent** is this table, never the admin's personal records. Never
//! logged: addresses, names, texts, letter ids, keys.
//!
//! [`mailbox::pull`]: super::mailbox::pull

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use shelfgauge_core::mail::{self, Envelope, Letter};

use super::auto_letters::Event;
use super::store::HubLibrary;
use super::sync::SyncError;
use super::{ClientError, HubClient, MailKeyOf, MailboxRecord, library_keys};
use crate::annotations::store::UserData;
use crate::hub::AccountId;
use crate::storage::StorageError;

/// The longest reply the admin may write, in characters.
pub const MAX_REPLY_CHARS: usize = 6000;

/// The longest reply in UTF-8 bytes: sealed and padded, it fits the hub's default
/// `[mail] max_letter_bytes` (16 KiB) whatever the script (Cyrillic takes two bytes a
/// letter; the reader app keeps the same bound).
pub const MAX_REPLY_BYTES: usize = 12_000;

/// A letter the library opened from its mailbox.
#[derive(Debug, Clone, PartialEq)]
pub struct Opened {
    /// The mailbox record id (what a reply names).
    pub record_id: String,
    /// The writer's account (public id), as the hub stamped it.
    pub correspondent: AccountId,
    /// The writer's library (public id).
    pub library: AccountId,
    /// The writer's address at the pull.
    pub address: String,
    /// The writer's mail key the letter opened with.
    pub key: MailKeyOf,
    /// When the hub took it (the letter's own `at` is the writer's claim).
    pub at: i64,
    /// The letter.
    pub letter: Letter,
}

/// Opens the mailbox letter `record` with the library's mail key of the generation it
/// names and the writer's key from the hub's stamp; `None` when it does not open (a
/// key changed meanwhile, a forgotten generation, a copy under another sender, junk).
pub fn open_letter(
    conn: &Connection,
    library: &HubLibrary,
    record: &MailboxRecord,
) -> Result<Option<Opened>, StorageError> {
    let (Some(data), Some(sender)) = (&record.data, &record.sender) else {
        return Ok(None);
    };
    let Some(key) = sender.mail else {
        return Ok(None);
    };
    let Ok(generation) = shelfgauge_core::crypto::sealed_key_id(data) else {
        return Ok(None);
    };
    let Some(pairs) = library_keys::by_generation(conn, generation)? else {
        return Ok(None);
    };
    let envelope = Envelope {
        sender: sender.account.as_bytes(),
        recipient: library.library_id.as_bytes(),
    };
    Ok(
        mail::open(&pairs.mail, &key.public, &envelope, &record.id, data)
            .ok()
            .map(|letter| Opened {
                record_id: record.id.clone(),
                correspondent: sender.account,
                library: sender.library,
                address: sender.address.clone(),
                key,
                at: record.created_at,
                letter,
            }),
    )
}

/// Keeps the opened letter (a resend changes nothing).
pub fn keep(conn: &Connection, opened: &Opened) -> Result<(), StorageError> {
    let attachments = Value::Array(opened.letter.attachments.clone()).to_string();
    conn.execute(
        "INSERT OR IGNORE INTO hub_letters (direction, letter_id, record_id, correspondent,
           library, address, name, text, attachments, in_reply_to, mail_generation,
           mail_public, at, quote)
         VALUES ('in', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            opened.letter.id,
            opened.record_id,
            opened.correspondent.to_string(),
            opened.library.to_string(),
            opened.address,
            opened.letter.from.name,
            opened.letter.text,
            attachments,
            opened.letter.reply_to,
            opened.key.generation,
            opened.key.public.as_slice(),
            opened.at,
            opened.letter.quote.as_deref().unwrap_or_default(),
        ],
    )?;
    Ok(())
}

/// A letter as Dashboard → Letters shows it; `at` is when the hub took a letter in, and
/// when the admin wrote a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The row's id here.
    pub id: i64,
    /// Whether it is the library's reply.
    pub out: bool,
    /// The display name in the letter.
    pub name: String,
    /// The text.
    pub text: String,
    /// A letter in: the part of an earlier letter it quotes (empty: none).
    pub quote: String,
    /// Its attachments (JSON objects with a `type`).
    pub attachments: Vec<Value>,
    /// When it was written.
    pub at: i64,
    /// For a reply: when the hub delivered it (`None` while it waits).
    pub sent_at: Option<i64>,
    /// For a reply: the hub's refusal.
    pub error: Option<String>,
    /// For an automatic letter (V3 Phase 55): its event.
    pub event: Option<Event>,
}

/// A person's letters with the library, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// The person (public id).
    pub correspondent: AccountId,
    /// Their address at their last letter.
    pub address: String,
    /// Their display name in their last letter.
    pub name: String,
    /// The letters.
    pub letters: Vec<Row>,
    /// Whether the library may still reply (a letter of theirs younger than
    /// `reply_days`).
    pub may_reply: bool,
}

/// Every conversation, the one with the newest letter first; `may_reply` against
/// `reply_days` (the hub's `[mail] library_reply_days`) at `now`.
pub fn conversations(
    conn: &Connection,
    reply_days: u32,
    now: i64,
) -> Result<Vec<Conversation>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT id, direction, correspondent, address, name, text, attachments, at, sent_at,
                error, quote, event, to_name
         FROM hub_letters ORDER BY at, id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, Option<i64>>(8)?,
            r.get::<_, Option<String>>(9)?,
            r.get::<_, String>(10)?,
            r.get::<_, Option<String>>(11)?,
            r.get::<_, String>(12)?,
        ))
    })?;
    let mut all: Vec<Conversation> = Vec::new();
    let since = now - i64::from(reply_days) * 86_400;
    for row in rows {
        let (
            id,
            direction,
            correspondent,
            address,
            name,
            text,
            attachments,
            at,
            sent_at,
            error,
            quote,
            event,
            to_name,
        ) = row?;
        let Ok(correspondent) = correspondent.parse::<AccountId>() else {
            continue;
        };
        let out = direction == "out";
        let row = Row {
            id,
            out,
            name: name.clone(),
            text,
            quote,
            attachments: serde_json::from_str(&attachments).unwrap_or_default(),
            at,
            sent_at,
            error,
            event: event.as_deref().and_then(Event::from_name),
        };
        let index = match all.iter().position(|c| c.correspondent == correspondent) {
            Some(i) => i,
            None => {
                all.push(Conversation {
                    correspondent,
                    address: address.clone(),
                    // An automatic letter is signed by the library: the person's name
                    // is kept beside it.
                    name: if event.is_some() {
                        to_name
                    } else {
                        name.clone()
                    },
                    letters: Vec::new(),
                    may_reply: false,
                });
                all.len() - 1
            }
        };
        let conversation = &mut all[index];
        if !out {
            conversation.address = address;
            conversation.name = name;
            conversation.may_reply |= at > since;
        }
        conversation.letters.push(row);
    }
    all.sort_by_key(|c| std::cmp::Reverse(c.letters.last().map_or(0, |l| l.at)));
    Ok(all)
}

/// The days a library may reply when its hub did not say (the hub's default).
pub const DEFAULT_REPLY_DAYS: u32 = 30;

/// How many people wrote a letter that no later reply answered (an automatic letter
/// answers none) and that the library may still answer: not older than `reply_days`
/// (the hub's `[mail] library_reply_days`) at `now`.
pub fn unanswered(conn: &Connection, reply_days: u32, now: i64) -> Result<usize, StorageError> {
    Ok(conn.query_row(
        "SELECT count(DISTINCT correspondent) FROM hub_letters i
         WHERE direction = 'in' AND at > ?1 AND NOT EXISTS (
           SELECT 1 FROM hub_letters o WHERE o.direction = 'out' AND o.event IS NULL
             AND o.correspondent = i.correspondent AND o.at >= i.at)",
        [now - i64::from(reply_days) * 86_400],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

/// Why a reply cannot be recorded.
#[derive(Debug, thiserror::Error)]
pub enum ReplyError {
    /// Nothing to say.
    #[error("Write something first.")]
    Empty,
    /// Longer than [`MAX_REPLY_CHARS`].
    #[error("A reply has at most {MAX_REPLY_CHARS} characters.")]
    TooLong,
    /// The person wrote nothing the library could answer.
    #[error("The library replies only to a letter it got.")]
    NoLetter,
    /// The database failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// Records the library's reply `text` to `correspondent`, signed `name` (the library's
/// name, the admin's after it if they chose to), answering the person's newest letter;
/// the library's next round sends it. The row's id.
pub fn reply(
    conn: &Connection,
    correspondent: &AccountId,
    name: &str,
    text: &str,
    now: i64,
) -> Result<i64, ReplyError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(ReplyError::Empty);
    }
    if text.chars().count() > MAX_REPLY_CHARS || text.len() > MAX_REPLY_BYTES {
        return Err(ReplyError::TooLong);
    }
    type Last = (String, String, String, String, Option<u32>, Option<Vec<u8>>);
    let last: Option<Last> = conn
        .query_row(
            "SELECT letter_id, record_id, library, address, mail_generation, mail_public
             FROM hub_letters WHERE direction = 'in' AND correspondent = ?1
             ORDER BY at DESC, id DESC LIMIT 1",
            [correspondent.to_string()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(StorageError::from)?;
    let Some((letter_id, record_id, library, address, generation, public)) = last else {
        return Err(ReplyError::NoLetter);
    };
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| StorageError::Random(e.to_string()))?;
    let name: String = name.chars().take(mail::MAX_NAME_CHARS).collect();
    conn.execute(
        "INSERT INTO hub_letters (direction, letter_id, record_id, correspondent, library,
           address, name, text, in_reply_to, mail_generation, mail_public, at)
         VALUES ('out', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            URL_SAFE_NO_PAD.encode(id),
            record_id,
            correspondent.to_string(),
            library,
            address,
            name,
            text,
            letter_id,
            generation,
            public,
            now,
        ],
    )
    .map_err(StorageError::from)?;
    Ok(conn.last_insert_rowid())
}

/// Deletes the library's copy of letter `id` (S19: never the other side's).
pub fn delete(conn: &Connection, id: i64) -> Result<bool, StorageError> {
    Ok(conn.execute("DELETE FROM hub_letters WHERE id = ?1", [id])? > 0)
}

/// Deletes the library's copies of every letter with `correspondent`.
pub fn delete_conversation(
    conn: &Connection,
    correspondent: &AccountId,
) -> Result<usize, StorageError> {
    Ok(conn.execute(
        "DELETE FROM hub_letters WHERE correspondent = ?1",
        [correspondent.to_string()],
    )?)
}

/// Whether a reply or an automatic letter waits to be sent.
pub fn has_work(conn: &Connection) -> Result<bool, StorageError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM hub_letters
             WHERE direction = 'out' AND sent_at IS NULL AND error IS NULL LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// A reply or an automatic letter waiting to be sent.
struct Pending {
    id: i64,
    letter: Letter,
    correspondent: AccountId,
    record_id: String,
    key: Option<MailKeyOf>,
}

/// The letters waiting, the admin's replies first (automatic letters never use up the
/// day before them); with `auto_to` only the automatic ones to that account.
fn pending(conn: &Connection, auto_to: Option<&str>) -> Result<Vec<Pending>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT id, letter_id, record_id, correspondent, name, text, in_reply_to,
                mail_generation, mail_public, at, event IS NOT NULL
         FROM hub_letters WHERE direction = 'out' AND sent_at IS NULL AND error IS NULL
           AND (?1 IS NULL OR (event IS NOT NULL AND correspondent = ?1))
         ORDER BY event IS NOT NULL, at, id",
    )?;
    let rows = stmt.query_map([auto_to], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<u32>>(7)?,
            r.get::<_, Option<Vec<u8>>>(8)?,
            r.get::<_, i64>(9)?,
            r.get::<_, bool>(10)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            letter_id,
            record_id,
            correspondent,
            name,
            text,
            reply_to,
            generation,
            public,
            at,
            auto,
        ) = row?;
        let Ok(correspondent) = correspondent.parse() else {
            continue;
        };
        let key = generation
            .zip(public.and_then(|p| p.try_into().ok()))
            .map(|(generation, public)| MailKeyOf { generation, public });
        out.push(Pending {
            id,
            letter: Letter {
                id: letter_id,
                at,
                from: mail::From {
                    name,
                    extra: Default::default(),
                },
                text,
                attachments: Vec::new(),
                auto,
                by_person: !auto,
                reply_to,
                quote: None,
                group: None,
                extra: Default::default(),
            },
            correspondent,
            record_id: record_id.unwrap_or_default(),
            key,
        });
    }
    Ok(out)
}

/// What [`send_pending`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sent {
    /// Letters delivered.
    pub sent: usize,
    /// Letters the hub refused for good (the refusal kept on the row).
    pub refused: usize,
}

fn seal_reply(
    conn: &Connection,
    library: &HubLibrary,
    pending: &Pending,
    key: &MailKeyOf,
) -> Result<Option<(Vec<u8>, u32)>, StorageError> {
    let Some(pairs) = library_keys::current(conn)? else {
        return Ok(None);
    };
    let mut ephemeral = [0u8; 32];
    getrandom::fill(&mut ephemeral).map_err(|e| StorageError::Random(e.to_string()))?;
    Ok(mail::seal(
        &pairs.mail,
        &key.public,
        key.generation,
        &Envelope {
            sender: library.library_id.as_bytes(),
            recipient: pending.correspondent.as_bytes(),
        },
        &pending.letter,
        ephemeral,
    )
    .ok()
    .map(|data| (data, pairs.generation)))
}

/// Sends the replies waiting (see the module): a reply refused for a changed key is
/// sealed again to the person's current key once; a refusal for good is kept on the
/// row for the admin. The hub unreachable leaves the rest for the next round. Runs
/// blocking HTTP; the database is locked only between the calls.
pub fn send_pending(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    now: i64,
) -> Result<Sent, SyncError> {
    let waiting = pending(&userdata.lock(), None)?;
    send(userdata, client, library, waiting, false, now)
}

/// Sends the automatic letters waiting for `account` now, before the library gives up
/// its right to write to them (V3 Phase 55: **Declined**, **Access removed**). What the
/// hub refuses, also for the day's limit, is given up: the letter never holds the
/// answer up. An unreachable hub is an error, and the caller's step runs again.
pub fn send_last(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    account: &str,
    now: i64,
) -> Result<Sent, SyncError> {
    let waiting = pending(&userdata.lock(), Some(account))?;
    send(userdata, client, library, waiting, true, now)
}

/// Sends `waiting`; with `last`, a refusal that passes is one for good.
fn send(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    waiting: Vec<Pending>,
    last: bool,
    now: i64,
) -> Result<Sent, SyncError> {
    let transient = |status: u16, code: &str| {
        if last {
            status >= 500
        } else {
            transient(status, code)
        }
    };
    let mut done = Sent::default();
    for mut reply in waiting {
        let mut tried_key = false;
        loop {
            let key = match reply.key {
                Some(key) => key,
                None => match client.library_mail_key(&library.token, &reply.correspondent) {
                    Ok(key) => {
                        tried_key = true;
                        key
                    }
                    Err(ClientError::Hub { code, status, .. }) if !transient(status, &code) => {
                        refuse(userdata, reply.id, &code)?;
                        done.refused += 1;
                        break;
                    }
                    Err(e) => return Err(e.into()),
                },
            };
            let Some((data, from_generation)) =
                seal_reply(&userdata.lock(), library, &reply, &key)?
            else {
                refuse(userdata, reply.id, "no_keys")?;
                done.refused += 1;
                break;
            };
            let sent = if reply.letter.auto {
                client.library_auto_letter(
                    &library.token,
                    &reply.correspondent,
                    &reply.letter.id,
                    key.generation,
                    from_generation,
                    &data,
                )
            } else {
                client.library_reply(
                    &library.token,
                    &reply.correspondent,
                    &reply.record_id,
                    &reply.letter.id,
                    key.generation,
                    from_generation,
                    &data,
                )
            };
            match sent {
                Ok(at) => {
                    userdata.lock().execute(
                        "UPDATE hub_letters SET sent_at = ?2, mail_generation = ?3,
                           mail_public = ?4 WHERE id = ?1",
                        params![reply.id, at.max(now), key.generation, key.public.as_slice()],
                    )?;
                    done.sent += 1;
                    break;
                }
                Err(ClientError::Hub { code, .. }) if code == "stale_keys" && !tried_key => {
                    reply.key = None;
                }
                Err(ClientError::Hub { code, status, .. }) if !transient(status, &code) => {
                    refuse(userdata, reply.id, &code)?;
                    done.refused += 1;
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(done)
}

/// A refusal that passes: the reply waits for a later round.
fn transient(status: u16, code: &str) -> bool {
    status >= 500
        || matches!(
            code,
            "mail_paused" | "mail_limit" | "rate_limited" | "suspended"
        )
}

fn refuse(userdata: &UserData, id: i64, code: &str) -> Result<(), StorageError> {
    userdata.lock().execute(
        "UPDATE hub_letters SET error = ?2 WHERE id = ?1",
        params![id, code],
    )?;
    Ok(())
}

/// A refusal of a letter in words, for Dashboard → Letters.
pub fn refusal_text(code: &str) -> &'static str {
    match code {
        "no_reply_allowance" => "the time to reply to this letter is over",
        // An automatic letter: the key is given only for who the library may write to.
        "not_found" => "the library may not write to this person any more",
        "mail_limit" | "rate_limited" => "the library sent as many letters today as the hub takes",
        "mail_paused" => "the hub’s operator paused letters",
        "no_such_address" => "this address no longer exists",
        "no_mail_key" => "this person cannot receive letters now",
        "quota_exceeded" => "their library is nearly full",
        "no_keys" => "the library has no keys on the hub",
        "stale_sender_key" => {
            "the library's keys on the hub differ from this computer's (Settings → Hub)"
        }
        "too_large" => "too long",
        _ => "the hub refused it",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelfgauge_core::crypto::MailKey;

    /// A letter in that quotes an earlier one (V3 Phase 53.2): kept with its quote and
    /// shown with it; one without has none.
    #[test]
    fn a_letter_in_keeps_its_quote() {
        let data = crate::annotations::store::UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let person: AccountId = "0123456789abcdef0123456789abcdef".parse().unwrap();
        let library: AccountId = "fedcba9876543210fedcba9876543210".parse().unwrap();
        let letter = |id: &str, quote: Option<&str>| Opened {
            record_id: format!("r-{id}"),
            correspondent: person,
            library,
            address: "olga.smiths".into(),
            key: MailKeyOf {
                generation: 1,
                public: [7; 32],
            },
            at: 100,
            letter: Letter {
                id: id.into(),
                at: 100,
                from: mail::From {
                    name: "Olga".into(),
                    extra: Default::default(),
                },
                text: "P.S. Any edition.".into(),
                attachments: Vec::new(),
                auto: false,
                by_person: false,
                reply_to: quote.map(|_| "l0".into()),
                quote: quote.map(str::to_owned),
                group: None,
                extra: Default::default(),
            },
        };
        keep(&conn, &letter("l1", Some("Do you have Moby-Dick?"))).unwrap();
        keep(&conn, &letter("l2", None)).unwrap();
        let all = conversations(&conn, 30, 100).unwrap();
        let quotes: Vec<&str> = all[0].letters.iter().map(|l| l.quote.as_str()).collect();
        assert_eq!(quotes, ["Do you have Moby-Dick?", ""]);
    }

    /// A reply as long as allowed fits the hub's default letter size, in Latin and in
    /// Cyrillic, with the longest name and reply id.
    #[test]
    fn the_longest_reply_fits_the_hubs_default_letter() {
        let max = crate::hub::config::MailConfig::default().max_letter_bytes as usize;
        for ch in ['a', 'ж'] {
            let text: String = std::iter::repeat_n(ch, MAX_REPLY_CHARS)
                .take(MAX_REPLY_BYTES / ch.len_utf8())
                .collect();
            let letter = Letter {
                id: "x".repeat(22),
                at: 1,
                from: mail::From {
                    name: "N".repeat(mail::MAX_NAME_CHARS),
                    extra: Default::default(),
                },
                text,
                attachments: Vec::new(),
                auto: false,
                by_person: true,
                reply_to: Some("y".repeat(mail::MAX_LETTER_ID)),
                quote: None,
                group: None,
                extra: Default::default(),
            };
            let sealed = mail::seal(
                &MailKey::from_seed([1; 32]),
                &MailKey::from_seed([2; 32]).public(),
                1,
                &Envelope {
                    sender: &[0; 16],
                    recipient: &[1; 16],
                },
                &letter,
                [3; 32],
            )
            .unwrap();
            assert!(sealed.len() <= max, "{ch}: {} > {max}", sealed.len());
        }
    }
}
