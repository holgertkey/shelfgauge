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
//! The mailbox is shared by the library's admins, and so are its marks (V3 Phase 56.3):
//! a letter in is read once one of them opened its conversation ([`mark_read`]), and
//! waits for a reply until one is written or an admin marks that none is needed
//! ([`set_no_reply`]).
//!
//! A person of another hub (V3 Phase 58.2) is kept by their network id
//! ([`super::elsewhere`]), with their hub and the id there beside it. A letter that their
//! hub does not take now waits for that hub, or that person, alone; the others go on.
//!
//! The library's **Sent** is this table, never the admin's personal records. Never
//! logged: addresses, names, texts, letter ids, keys.
//!
//! [`mailbox::pull`]: super::mailbox::pull

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use shelfgauge_core::mail::{self, Envelope, Letter};

use super::auto_letters::Event;
use super::elsewhere;
use super::store::HubLibrary;
use super::sync::SyncError;
use super::{ClientError, Correspondent, HubClient, MailKeyOf, MailboxRecord, library_keys};
use crate::annotations::store::UserData;
use crate::hub::AccountId;
use crate::storage::StorageError;

/// The longest reply the admin may write, in characters.
pub const MAX_REPLY_CHARS: usize = 6000;

/// The longest reply in UTF-8 bytes: sealed and padded, it fits the hub's default
/// `[mail] max_letter_bytes` (16 KiB) whatever the script (Cyrillic takes two bytes a
/// letter; the reader app keeps the same bound).
pub const MAX_REPLY_BYTES: usize = 12_000;

/// The longest start of a letter a reply quotes, in characters (the reader app quotes
/// as much when nothing is selected).
const QUOTE_START_CHARS: usize = 300;

/// A letter the library opened from its mailbox.
#[derive(Debug, Clone, PartialEq)]
pub struct Opened {
    /// The mailbox record id (what a reply names).
    pub record_id: String,
    /// The writer's account, as the hub stamped it: the public id, or the network id of one
    /// of another hub.
    pub correspondent: AccountId,
    /// The writer's library, likewise.
    pub library: AccountId,
    /// The writer's address at the pull (with the hub, when it is another one).
    pub address: String,
    /// The writer's hub when it is another one, and their account's id there.
    pub elsewhere: Option<(String, AccountId)>,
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
    let hub = sender.hub.as_deref();
    let correspondent = elsewhere::key(hub, &sender.account);
    let bound = elsewhere::bound(library, &correspondent, hub);
    let ends = bound.ends();
    let envelope = Envelope {
        sender: ends.requester,
        recipient: ends.library,
        between_hubs: ends.between_hubs,
    };
    Ok(
        mail::open(&pairs.mail, &key.public, &envelope, &record.id, data)
            .ok()
            .map(|letter| Opened {
                record_id: record.id.clone(),
                correspondent,
                library: elsewhere::key(hub, &sender.library),
                address: elsewhere::address(hub, &sender.address),
                elsewhere: sender.hub.clone().map(|hub| (hub, sender.account)),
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
           mail_public, at, quote, hub, hub_account)
         VALUES ('in', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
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
            opened.elsewhere.as_ref().map(|(hub, _)| hub),
            opened.elsewhere.as_ref().map(|(_, id)| id.to_string()),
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
    /// The part of an earlier letter it quotes (empty: none).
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
    /// A letter in no admin has opened yet.
    pub unread: bool,
}

/// A person's letters with the library, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// The person ([`Opened::correspondent`]).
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
    /// Whether it waits for the admin's reply ([`unanswered`] counts these).
    pub waiting: bool,
    /// Whether a letter that could still be answered, and was not, is marked as needing
    /// no reply.
    pub no_reply: bool,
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
                error, quote, event, to_name, direction = 'in' AND read_at IS NULL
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
            r.get::<_, bool>(13)?,
        ))
    })?;
    let waiting = open_letters(conn, reply_days, now, false)?;
    let no_reply = open_letters(conn, reply_days, now, true)?;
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
            unread,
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
            unread,
        };
        let index = match all.iter().position(|c| c.correspondent == correspondent) {
            Some(i) => i,
            None => {
                let account = correspondent.to_string();
                all.push(Conversation {
                    waiting: waiting.contains(&account),
                    no_reply: no_reply.contains(&account),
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

/// The people with a letter that no later reply answered (an automatic letter answers
/// none) and that the library may still answer: not older than `reply_days` (the hub's
/// `[mail] library_reply_days`) at `now`. With `marked` those letters marked as needing
/// no reply, else those that are not.
fn open_letters(
    conn: &Connection,
    reply_days: u32,
    now: i64,
    marked: bool,
) -> Result<HashSet<String>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT correspondent FROM hub_letters i
         WHERE direction = 'in' AND at > ?1 AND (no_reply_at IS NOT NULL) = ?2
           AND NOT EXISTS (
             SELECT 1 FROM hub_letters o WHERE o.direction = 'out' AND o.event IS NULL
               AND o.correspondent = i.correspondent AND o.at >= i.at)",
    )?;
    let rows = stmt.query_map(params![now - i64::from(reply_days) * 86_400, marked], |r| {
        r.get(0)
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// How many people wait for the admin's reply: they wrote a letter that no later reply
/// answered (an automatic letter answers none), that is not marked as needing none
/// ([`set_no_reply`]), and that the library may still answer: not older than
/// `reply_days` (the hub's `[mail] library_reply_days`) at `now`.
pub fn unanswered(conn: &Connection, reply_days: u32, now: i64) -> Result<usize, StorageError> {
    Ok(open_letters(conn, reply_days, now, false)?.len())
}

/// Marks the letters from `correspondent` up to the row `upto` as read: what the admin
/// was shown, not a letter that came meanwhile.
pub fn mark_read(
    conn: &Connection,
    correspondent: &AccountId,
    upto: i64,
    now: i64,
) -> Result<usize, StorageError> {
    Ok(conn.execute(
        "UPDATE hub_letters SET read_at = ?3
         WHERE direction = 'in' AND correspondent = ?1 AND id <= ?2 AND read_at IS NULL",
        params![correspondent.to_string(), upto, now],
    )?)
}

/// Marks the letters from `correspondent` up to the row `upto` as needing no reply; a
/// letter that comes later waits again. Without `upto` the marks are taken off.
pub fn set_no_reply(
    conn: &Connection,
    correspondent: &AccountId,
    upto: Option<i64>,
    now: i64,
) -> Result<usize, StorageError> {
    let account = correspondent.to_string();
    Ok(match upto {
        Some(upto) => conn.execute(
            "UPDATE hub_letters SET no_reply_at = ?3
             WHERE direction = 'in' AND correspondent = ?1 AND id <= ?2 AND no_reply_at IS NULL",
            params![account, upto, now],
        )?,
        None => conn.execute(
            "UPDATE hub_letters SET no_reply_at = NULL WHERE correspondent = ?1",
            [account],
        )?,
    })
}

/// What a reply to a letter with `text` quotes of it: its first paragraph on one line,
/// cut at a word.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub_client::letters::quote_start;
///
/// assert_eq!(quote_start("Do you have\nMoby-Dick?\n\nThanks!"), "Do you have Moby-Dick?");
/// ```
pub fn quote_start(text: &str) -> String {
    let mut out = String::new();
    let mut chars = 0;
    let first = text
        .trim()
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .flat_map(str::split_whitespace);
    for word in first {
        let space = usize::from(!out.is_empty());
        let len = word.chars().count();
        if chars + space + len > QUOTE_START_CHARS {
            if out.is_empty() {
                out.extend(word.chars().take(QUOTE_START_CHARS));
            }
            out.push('…');
            break;
        }
        if space == 1 {
            out.push(' ');
        }
        out.push_str(word);
        chars += space + len;
    }
    out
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
    /// Within those bounds, but larger than the hub takes (`[mail] max_letter_bytes`).
    #[error("This reply is too long for the library's hub: shorten it.")]
    TooLongForHub,
    /// The person wrote nothing the library could answer.
    #[error("The library replies only to a letter it got.")]
    NoLetter,
    /// The letter to quote is not in the conversation (any more).
    #[error("The letter you quoted is no longer here.")]
    NoQuoted,
    /// The database failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// Records the library's reply `text` to `correspondent`, signed `name` (the library's
/// name, the admin's after it if they chose to), answering the person's newest letter;
/// the library's next round sends it. With `quoted`, a row of the conversation, the reply
/// names that letter and quotes its start ([`quote_start`]). `max_letter_bytes` is the
/// largest sealed letter the hub takes, if it said. The row's id.
pub fn reply(
    conn: &Connection,
    correspondent: &AccountId,
    name: &str,
    text: &str,
    quoted: Option<i64>,
    max_letter_bytes: Option<u32>,
    now: i64,
) -> Result<i64, ReplyError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(ReplyError::Empty);
    }
    if text.chars().count() > MAX_REPLY_CHARS || text.len() > MAX_REPLY_BYTES {
        return Err(ReplyError::TooLong);
    }
    type Last = (
        String,
        String,
        String,
        String,
        Option<u32>,
        Option<Vec<u8>>,
        Option<(String, AccountId)>,
    );
    let last: Option<Last> = conn
        .query_row(
            "SELECT letter_id, record_id, library, address, mail_generation, mail_public,
                    hub, hub_account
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
                    elsewhere::of_row(r, 6)?,
                ))
            },
        )
        .optional()
        .map_err(StorageError::from)?;
    let Some((letter_id, record_id, library, address, generation, public, their_hub)) = last else {
        return Err(ReplyError::NoLetter);
    };
    // The hub is told the newest letter's record in any case (its reply allowance); only
    // the sealed letter names the quoted one.
    let (answers, quote) = match quoted {
        None => (letter_id, String::new()),
        Some(row) => conn
            .query_row(
                "SELECT letter_id, text FROM hub_letters WHERE id = ?1 AND correspondent = ?2",
                params![row, correspondent.to_string()],
                |r| Ok((r.get(0)?, quote_start(&r.get::<_, String>(1)?))),
            )
            .optional()
            .map_err(StorageError::from)?
            .ok_or(ReplyError::NoQuoted)?,
    };
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| StorageError::Random(e.to_string()))?;
    let id = URL_SAFE_NO_PAD.encode(id);
    let name: String = name.chars().take(mail::MAX_NAME_CHARS).collect();
    let letter = letter_out(id, now, name, text.to_owned(), Some(answers), quote, false);
    if !fits(&letter, max_letter_bytes) {
        return Err(ReplyError::TooLongForHub);
    }
    conn.execute(
        "INSERT INTO hub_letters (direction, letter_id, record_id, correspondent, library,
           address, name, text, in_reply_to, mail_generation, mail_public, at, quote, hub,
           hub_account)
         VALUES ('out', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            letter.id,
            record_id,
            correspondent.to_string(),
            library,
            address,
            letter.from.name,
            letter.text,
            letter.reply_to,
            generation,
            public,
            now,
            letter.quote.unwrap_or_default(),
            their_hub.as_ref().map(|(hub, _)| hub),
            their_hub.as_ref().map(|(_, id)| id.to_string()),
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

/// A letter from the library as it is sealed: automatic, or an admin's reply.
fn letter_out(
    id: String,
    at: i64,
    name: String,
    text: String,
    reply_to: Option<String>,
    quote: String,
    auto: bool,
) -> Letter {
    Letter {
        id,
        at,
        from: mail::From {
            name,
            extra: Default::default(),
        },
        text,
        attachments: Vec::new(),
        auto,
        by_person: !auto,
        // The format takes a quote only of a letter it answers.
        quote: (!quote.is_empty() && reply_to.is_some()).then_some(quote),
        reply_to,
        group: None,
        extra: Default::default(),
    }
}

/// Whether `letter` sealed is within `max` bytes (`None`: the hub did not say).
fn fits(letter: &Letter, max: Option<u32>) -> bool {
    max.is_none_or(|max| letter.sealed_len() <= max as usize)
}

/// Cuts the text of the automatic letter `letter` to what the hub takes: nobody is
/// there to shorten it.
fn cut_to(letter: &mut Letter, max: Option<u32>) {
    if fits(letter, max) {
        return;
    }
    let text: Vec<char> = std::mem::take(&mut letter.text).chars().collect();
    let (mut low, mut high) = (0, text.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        letter.text = text[..middle].iter().collect();
        if fits(letter, max) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    letter.text = text[..low].iter().collect();
}

/// A reply or an automatic letter waiting to be sent.
struct Pending {
    id: i64,
    letter: Letter,
    correspondent: AccountId,
    /// Their hub when it is another one, and their id there.
    elsewhere: Option<(String, AccountId)>,
    record_id: String,
    key: Option<MailKeyOf>,
}

impl Pending {
    fn hub(&self) -> Option<&str> {
        self.elsewhere.as_ref().map(|(hub, _)| hub.as_str())
    }

    /// The person as the hub names them.
    fn to(&self) -> Correspondent<'_> {
        match &self.elsewhere {
            Some((hub, id)) => Correspondent {
                id,
                hub: Some(hub.as_str()),
            },
            None => Correspondent {
                id: &self.correspondent,
                hub: None,
            },
        }
    }
}

/// The letters waiting, the admin's replies first (automatic letters never use up the
/// day before them); with `auto_to` only the automatic ones to that account.
fn pending(conn: &Connection, auto_to: Option<&str>) -> Result<Vec<Pending>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT id, letter_id, record_id, correspondent, name, text, in_reply_to,
                mail_generation, mail_public, at, event IS NOT NULL, quote, hub, hub_account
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
            r.get::<_, String>(11)?,
            elsewhere::of_row(r, 12)?,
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
            quote,
            elsewhere,
        ) = row?;
        let Ok(correspondent) = correspondent.parse() else {
            continue;
        };
        let key = generation
            .zip(public.and_then(|p| p.try_into().ok()))
            .map(|(generation, public)| MailKeyOf { generation, public });
        out.push(Pending {
            id,
            letter: letter_out(letter_id, at, name, text, reply_to, quote, auto),
            correspondent,
            elsewhere,
            record_id: record_id.unwrap_or_default(),
            key,
        });
    }
    Ok(out)
}

/// The longest that the letters to one other hub take in a round: a hub that is slow, but
/// answers, delays those of others no longer.
const HUB_TURN: Duration = Duration::from_secs(20);

/// The time each other hub took in a round.
#[derive(Default)]
struct Turns(HashMap<String, Duration>);

impl Turns {
    fn is_over(&self, hub: &str) -> bool {
        self.0.get(hub).is_some_and(|t| *t >= HUB_TURN)
    }

    fn took(&mut self, hub: &str, time: Duration) {
        *self.0.entry(hub.to_owned()).or_default() += time;
    }
}

/// Gives up the automatic letters still waiting for `account`, a person of another hub whose
/// access ends: their hub did not take them, and the right to write goes.
pub fn give_up(conn: &Connection, account: &str) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_letters SET error = 'access_ended'
         WHERE direction = 'out' AND event IS NOT NULL AND hub IS NOT NULL
           AND sent_at IS NULL AND error IS NULL AND correspondent = ?1",
        [account],
    )?;
    Ok(())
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
    let bound = elsewhere::bound(library, &pending.correspondent, pending.hub());
    let ends = bound.ends();
    let mut ephemeral = [0u8; 32];
    getrandom::fill(&mut ephemeral).map_err(|e| StorageError::Random(e.to_string()))?;
    Ok(mail::seal(
        &pairs.mail,
        &key.public,
        key.generation,
        &Envelope {
            sender: ends.library,
            recipient: ends.requester,
            between_hubs: ends.between_hubs,
        },
        &pending.letter,
        ephemeral,
    )
    .ok()
    .map(|data| (data, pairs.generation)))
}

/// Sends the replies waiting (see the module): a reply refused for a changed key is
/// sealed again to the person's current key once; a refusal for good is kept on the
/// row for the admin. The hub unreachable leaves the rest for the next round; another hub
/// that takes nothing now, only the letters to its people. Runs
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
/// answer up. An unreachable hub is an error, also the person's, and the caller's step runs
/// again; nothing is sent while calls about them wait ([`elsewhere::waits`]).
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
    // The hub's largest letter, for the automatic ones; not known, the hub judges.
    let max = if waiting.iter().any(|w| w.letter.auto) {
        (client.info_recent(super::ROUND_INFO_AGE).ok())
            .and_then(|info| info.mail)
            .map(|mail| mail.max_letter_bytes)
    } else {
        None
    };
    let mut turns = Turns::default();
    for mut reply in waiting {
        if reply.letter.auto {
            cut_to(&mut reply.letter, max);
        }
        let account = reply.correspondent.to_string();
        let hub = reply.hub().map(str::to_owned);
        let hub = hub.as_deref();
        if hub.is_some() && elsewhere::waits(&userdata.lock(), hub, &account, now)? {
            continue;
        }
        if hub.is_some_and(|hub| turns.is_over(hub)) {
            continue;
        }
        let started = Instant::now();
        // Whether the failure is about another hub, or one person there, only.
        let elsewhere_only = |e: &ClientError| match last {
            true => hub.is_some() && elsewhere::is_whole_hub(e),
            false => hub.is_some() && elsewhere::holds_up(hub, e),
        };
        let mut tried_key = false;
        loop {
            let key = match reply.key {
                Some(key) => key,
                None => match client.library_mail_key(&library.token, reply.to()) {
                    Ok(key) => {
                        tried_key = true;
                        key
                    }
                    Err(e) if elsewhere_only(&e) && !last => {
                        elsewhere::failed(&userdata.lock(), hub, &account, &e, now)?;
                        break;
                    }
                    Err(e) if elsewhere_only(&e) => return Err(e.into()),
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
                    reply.to(),
                    &reply.letter.id,
                    key.generation,
                    from_generation,
                    &data,
                )
            } else {
                client.library_reply(
                    &library.token,
                    reply.to(),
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
                           mail_public = ?4, text = ?5 WHERE id = ?1",
                        params![
                            reply.id,
                            at.max(now),
                            key.generation,
                            key.public.as_slice(),
                            reply.letter.text
                        ],
                    )?;
                    if hub.is_some() {
                        elsewhere::came_through(&userdata.lock(), hub, &account)?;
                    }
                    done.sent += 1;
                    break;
                }
                Err(e) if elsewhere_only(&e) && !last => {
                    elsewhere::failed(&userdata.lock(), hub, &account, &e, now)?;
                    break;
                }
                Err(e) if elsewhere_only(&e) => return Err(e.into()),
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
        if let Some(hub) = hub {
            turns.took(hub, started.elapsed());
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
        "access_ended" => "their hub did not answer before the access ended",
        "not_allowed" => "this person takes no letters from the library",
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

    const DAY: i64 = 86_400;

    fn person() -> AccountId {
        "0123456789abcdef0123456789abcdef".parse().unwrap()
    }

    fn letter(id: &str, quote: Option<&str>) -> Opened {
        Opened {
            record_id: format!("r-{id}"),
            correspondent: person(),
            library: "fedcba9876543210fedcba9876543210".parse().unwrap(),
            address: "olga.smiths".into(),
            elsewhere: None,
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
        }
    }

    #[test]
    fn a_slow_hub_has_a_turn_of_its_own() {
        let mut turns = Turns::default();
        turns.took("slow.example", HUB_TURN / 2);
        assert!(!turns.is_over("slow.example"));
        turns.took("slow.example", HUB_TURN / 2);
        assert!(turns.is_over("slow.example"));
        assert!(!turns.is_over("other.example"));
    }

    /// Reading and **No reply needed** count for the letters shown only: one that comes
    /// later is unread and waits again; a written reply ends the waiting too.
    #[test]
    fn marks_hold_until_the_next_letter() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let at = |at| {
            let all = conversations(&conn, 30, at).unwrap();
            let c = &all[0];
            assert_eq!(
                unanswered(&conn, 30, at).unwrap(),
                usize::from(c.waiting),
                "the number and the list agree"
            );
            let unread = c.letters.iter().filter(|l| l.unread).count();
            (c.waiting, c.no_reply, unread)
        };
        keep(&conn, &letter("l1", None)).unwrap();
        assert_eq!(at(100), (true, false, 1));
        let first: i64 = conn
            .query_row("SELECT id FROM hub_letters", [], |r| r.get(0))
            .unwrap();
        let second = Opened {
            at: 200,
            ..letter("l2", None)
        };
        keep(&conn, &second).unwrap();
        // The second came after the page was shown.
        mark_read(&conn, &person(), first, 210).unwrap();
        set_no_reply(&conn, &person(), Some(first), 210).unwrap();
        assert_eq!(at(220), (true, true, 1));
        mark_read(&conn, &person(), first + 1, 230).unwrap();
        set_no_reply(&conn, &person(), Some(first + 1), 230).unwrap();
        assert_eq!(at(240), (false, true, 0));
        set_no_reply(&conn, &person(), None, 250).unwrap();
        assert_eq!(at(260), (true, false, 0));
        // Past the time to reply nothing waits, marked or not.
        assert_eq!(at(200 + 30 * DAY), (false, false, 0));
        reply(&conn, &person(), "Smiths", "Yes.", None, None, 270).unwrap();
        assert_eq!(at(280), (false, false, 0));
    }

    /// A reply that quotes names the quoted letter inside and the newest one to the hub;
    /// a letter of another conversation, or a deleted one, is not quoted.
    #[test]
    fn a_reply_quotes_a_letter_of_its_conversation() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        keep(&conn, &letter("l1", None)).unwrap();
        let first: i64 = conn
            .query_row("SELECT id FROM hub_letters", [], |r| r.get(0))
            .unwrap();
        let newest = Opened {
            at: 200,
            ..letter("l2", None)
        };
        keep(&conn, &newest).unwrap();
        let say = |quoted| reply(&conn, &person(), "Smiths", "Yes.", quoted, None, 300);
        say(Some(first)).unwrap();
        say(None).unwrap();
        assert!(matches!(say(Some(99)), Err(ReplyError::NoQuoted)));
        let sent = pending(&conn, None).unwrap();
        let told: Vec<_> = sent
            .iter()
            .map(|p| {
                p.letter.check().unwrap();
                (
                    p.record_id.as_str(),
                    p.letter.reply_to.as_deref(),
                    p.letter.quote.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            told,
            [
                ("r-l2", Some("l1"), Some("P.S. Any edition.")),
                ("r-l2", Some("l2"), None),
            ]
        );
    }

    #[test]
    fn a_quote_is_cut_at_a_word() {
        assert_eq!(quote_start("  One\ntwo \n \nthree"), "One two");
        assert_eq!(quote_start(""), "");
        let long = quote_start(&"word ".repeat(100));
        assert!(long.ends_with("word…"), "{long}");
        assert!(long.chars().count() <= QUOTE_START_CHARS + 1);
        let one = quote_start(&"ж".repeat(1000));
        assert_eq!(one.chars().count(), QUOTE_START_CHARS + 1);
        assert!(one.chars().count() <= mail::MAX_QUOTE_CHARS);
    }

    /// A letter in that quotes an earlier one (V3 Phase 53.2): kept with its quote and
    /// shown with it; one without has none.
    #[test]
    fn a_letter_in_keeps_its_quote() {
        let data = crate::annotations::store::UserData::open_in_memory().unwrap();
        let conn = data.lock();
        keep(&conn, &letter("l1", Some("Do you have Moby-Dick?"))).unwrap();
        keep(&conn, &letter("l2", None)).unwrap();
        let all = conversations(&conn, 30, 100).unwrap();
        assert!(all[0].letters.iter().all(|l| l.unread));
        let quotes: Vec<&str> = all[0].letters.iter().map(|l| l.quote.as_str()).collect();
        assert_eq!(quotes, ["Do you have Moby-Dick?", ""]);
    }

    /// V3 Phase 56.12: a reply is measured against the hub's own letter size before it
    /// is kept; an automatic letter is cut to it.
    #[test]
    fn a_smaller_letter_size_of_the_hub_is_known_before_sending() {
        let data = crate::annotations::store::UserData::open_in_memory().unwrap();
        let conn = data.lock();
        keep(&conn, &letter("l1", None)).unwrap();
        let say = |text: &str, max| reply(&conn, &person(), "Smiths", text, None, max, 300);
        let long = "ж".repeat(1500);
        assert!(matches!(
            say(&long, Some(2048)),
            Err(ReplyError::TooLongForHub)
        ));
        assert!(!has_work(&conn).unwrap(), "nothing is kept");
        say(&long, None).unwrap();
        say("Yes.", Some(1024)).unwrap();

        let mut auto = pending(&conn, None).unwrap().remove(0).letter;
        assert_eq!(auto.text, long);
        cut_to(&mut auto, None);
        assert_eq!(auto.text, long);
        cut_to(&mut auto, Some(2048));
        let cut = auto.text.chars().count();
        assert!(cut > 500 && cut < 1500, "{cut}");
        assert!(fits(&auto, Some(2048)));
        auto.text.push_str(&"ж".repeat(100));
        assert!(!fits(&auto, Some(2048)), "no shorter than needed");
    }

    /// A reply as long as allowed fits the hub's default letter size, in Latin and in
    /// Cyrillic, with the longest name, reply id and quote.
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
                quote: Some(quote_start(&ch.to_string().repeat(MAX_REPLY_CHARS))),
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
                    between_hubs: false,
                },
                &letter,
                [3; 32],
            )
            .unwrap();
            assert!(sealed.len() <= max, "{ch}: {} > {max}", sealed.len());
        }
    }
}
