//! Sharing books with people of other libraries this library granted access (V3 Phase
//! 52, concept section 4 "Delivery of a lent book"; formats in
//! [`shelfgauge_core::access`], the hub's side in `src/hub/mailbox.rs` and
//! `/api/lent`).
//!
//! A person with access asks for a book of the audience catalog: a `book_request` in
//! the library's mailbox, sealed to its seal key (S15), kept in `hub_mailbox` by the
//! pull. The library's round ([`crate::web::hub_sync`]) takes each one up:
//!
//! - [`plan`] decides from what the library holds *now*: no grant for the sender (or a
//!   request answered before) → deleted unanswered; sharing switched off here or on
//!   the hub → **Cannot share** `off`; the book not in a folder shown to other
//!   libraries now → `closed`; the person's books of the day used up → `limit`.
//! - Otherwise a `receipt` `seen` under the grant key, then the copy: one already on
//!   the hub (`hub_lent`, under the current audience key generation, a day left at
//!   least, still in the hub's listing) is reused, else a new one is published, its
//!   manifest header sealed under the audience key ([`audience_header`]). Then a
//!   `lent_book` with the publication and its book key, and the request deleted.
//!
//! Every message goes through the grant's reply token, under a record id of its own
//! request ([`reply_id`]): the receipt under the request's id, the `lent_book` under
//! another, so a device's late deletion of the receipt it took never deletes the book
//! (a device's deletion is not conditional). The grant's message counter is stored
//! before a message goes
//! out (as [`super::audience`]). A request is answered once ([`record`] in
//! `hub_shared`, read by [`plan`]).
//!
//! The switch ([`Settings`]) is off by default, and the hub's `[lending] outsiders`
//! must be on too ([`Effective`]). Change audience key leaves live copies as they are
//! (they go within days; the next request publishes under the new generation).
//!
//! Never logged: tokens, keys, addresses, book ids, titles.

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{Connection, OptionalExtension, params};
use shelfgauge_core::access::{
    self as core, BookRequest, LentBook, Message, REFUSED, Receipt, SEEN, book_text,
};
use shelfgauge_core::catalog::BookId;
use shelfgauge_core::mailbox::BOOK_REQUEST;
use shelfgauge_core::publication::{AUDIENCE_BOOK_KEY_KIND, AUDIENCE_SCOPE, KeyHeader};

use super::auto_letters::{self, Event, Values};
use super::elsewhere;
use super::keys::{AccountKey, seal_record};
use super::store::HubLibrary;
use super::sync::SyncError;
use super::{HubClient, HubLending};
use crate::annotations::store::UserData;
use crate::hub::AccountId;
use crate::publication::BookKey;
use crate::publication::format::PublicationId;
use crate::storage::StorageError;

const DAY: i64 = 86_400;

/// A copy is reused only while it stays on the hub at least this long.
pub const REUSE_MARGIN: i64 = DAY;

/// The admin's sharing settings (`sharing`, userdata v22).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    /// **Share books with people who have access** (off by default).
    pub enabled: bool,
    /// Books one person may get per day (`None`: the hub's most).
    pub books_per_day: Option<u32>,
    /// Days a copy stays on the hub (`None`: the hub's most).
    pub copy_days: Option<u32>,
}

/// The sharing settings.
pub fn settings(conn: &Connection) -> Result<Settings, StorageError> {
    Ok(conn
        .query_row(
            "SELECT enabled, books_per_day, copy_days FROM sharing WHERE id = 1",
            [],
            |r| {
                Ok(Settings {
                    enabled: r.get(0)?,
                    books_per_day: r.get(1)?,
                    copy_days: r.get(2)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

/// Stores the sharing settings.
pub fn set_settings(conn: &Connection, settings: &Settings) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO sharing (id, enabled, books_per_day, copy_days) VALUES (1, ?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET enabled = excluded.enabled,
           books_per_day = excluded.books_per_day, copy_days = excluded.copy_days",
        params![settings.enabled, settings.books_per_day, settings.copy_days],
    )?;
    Ok(())
}

/// The settings in force with the hub's: whether books are shared, how many per
/// person and day, how many days a copy stays (each within the hub's most).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effective {
    /// Both switches on.
    pub on: bool,
    /// Books per person and day.
    pub books_per_day: u32,
    /// Days a copy stays.
    pub copy_days: u32,
}

impl Effective {
    /// `settings` within the hub's `lending` (`None`: a hub that shares nothing).
    pub fn of(settings: &Settings, lending: Option<&HubLending>) -> Self {
        let hub_on = lending.is_some_and(|l| l.outsiders);
        let max_books = lending.and_then(|l| l.book_requests_per_day).unwrap_or(1);
        let max_days = lending.and_then(|l| l.max_lent_copy_days).unwrap_or(1);
        Self {
            on: settings.enabled && hub_on,
            books_per_day: settings
                .books_per_day
                .unwrap_or(max_books)
                .clamp(1, max_books.max(1)),
            copy_days: settings
                .copy_days
                .unwrap_or(max_days)
                .clamp(1, max_days.max(1)),
        }
    }
}

/// A book request kept from the mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// The request's record id.
    pub record_id: String,
    /// The sender's account as the grants name it ([`super::elsewhere::key`]).
    pub account: AccountId,
    /// The request; `None` when it is not readable.
    pub request: Option<BookRequest>,
}

/// The book requests kept at `now`, oldest first.
pub fn asked(conn: &Connection, now: i64) -> Result<Vec<Asked>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT record_id, sender_account, plain FROM hub_mailbox
         WHERE kind = ?1 AND expires_at > ?2 ORDER BY created_at, record_id",
    )?;
    let rows = stmt.query_map(params![BOOK_REQUEST, now], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Vec<u8>>(2)?,
        ))
    })?;
    let mut list = Vec::new();
    for row in rows {
        let (record_id, account, plain) = row?;
        let Ok(account) = account.parse::<AccountId>() else {
            continue;
        };
        list.push(Asked {
            record_id,
            account,
            request: core::read_plain_book_request(&plain).ok(),
        });
    }
    Ok(list)
}

/// Whether a book request waits.
pub fn has_work(conn: &Connection, now: i64) -> Result<bool, StorageError> {
    Ok(conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM hub_mailbox WHERE kind = ?1 AND expires_at > ?2)",
            params![BOOK_REQUEST, now],
            |r| r.get(0),
        )
        .unwrap_or(false))
}

/// What to do with a book request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Delete it unanswered: no grant for the sender, answered before, unreadable.
    Drop,
    /// Answer **Cannot share** with this reason.
    Refuse(&'static str),
    /// Share the library's book with this id (of the index).
    Share(i64),
}

/// Decides a book request from what the library holds now: `books` are the books in
/// the folders shown to other libraries, by catalog id.
pub fn plan(
    conn: &Connection,
    asked: &Asked,
    effective: &Effective,
    books: &HashMap<BookId, i64>,
    now: i64,
) -> Result<Plan, StorageError> {
    let Some(request) = &asked.request else {
        return Ok(Plan::Drop);
    };
    let account = asked.account.to_string();
    // The right to books, when they have access at all.
    let books_allowed: Option<bool> = conn
        .query_row(
            "SELECT books FROM hub_grants WHERE account = ?1 AND state = 'granted'",
            [&account],
            |r| r.get(0),
        )
        .optional()?;
    let answered = conn
        .query_row(
            "SELECT 1 FROM hub_shared WHERE account = ?1 AND request_id = ?2",
            params![account, asked.record_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let Some(books_allowed) = books_allowed.filter(|_| !answered) else {
        return Ok(Plan::Drop);
    };
    if !effective.on {
        return Ok(Plan::Refuse("off"));
    }
    // The catalog only (V3 Phase 56.4).
    if !books_allowed {
        return Ok(Plan::Refuse("not-allowed"));
    }
    let Some(&book) = request
        .book
        .parse::<BookId>()
        .ok()
        .and_then(|id| books.get(&id))
    else {
        return Ok(Plan::Refuse("closed"));
    };
    let today: i64 = conn.query_row(
        "SELECT count(*) FROM hub_shared WHERE account = ?1 AND outcome = 'shared' AND at > ?2",
        params![account, now - DAY],
        |r| r.get(0),
    )?;
    if today >= i64::from(effective.books_per_day) {
        return Ok(Plan::Refuse("limit"));
    }
    Ok(Plan::Share(book))
}

/// Notes that request `record_id` of `account` was answered (`outcome`: `shared` or the
/// refusal's reason) and deletes it here; entries older than a week go.
pub fn record(
    conn: &Connection,
    asked: &Asked,
    outcome: &str,
    now: i64,
) -> Result<(), StorageError> {
    let book = asked.request.as_ref().map_or("", |r| r.book.as_str());
    conn.execute(
        "INSERT OR REPLACE INTO hub_shared (account, request_id, book, outcome, at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            asked.account.to_string(),
            asked.record_id,
            book,
            outcome,
            now
        ],
    )?;
    conn.execute(
        "DELETE FROM hub_mailbox WHERE record_id = ?1 AND kind = ?2",
        params![asked.record_id, BOOK_REQUEST],
    )?;
    // A request id comes back only within the hub's book request days (at most 30).
    conn.execute("DELETE FROM hub_shared WHERE at <= ?1", [now - 31 * DAY])?;
    Ok(())
}

/// A shared copy on the hub (`hub_lent`).
#[derive(Clone, PartialEq, Eq)]
pub struct Lent {
    /// The book's content key.
    pub content_key: Vec<u8>,
    /// The publication.
    pub publication: PublicationId,
    /// Its book key.
    pub book_key: [u8; 32],
    /// The audience key generation that sealed its header.
    pub key_id: u32,
    /// The publication format version.
    pub format_version: u16,
    /// The title.
    pub title: String,
    /// The authors, joined.
    pub authors: String,
    /// When it was published.
    pub created_at: i64,
    /// When it goes.
    pub expires_at: i64,
}

impl std::fmt::Debug for Lent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lent")
            .field("publication", &self.publication)
            .field("key_id", &self.key_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The copy of the book with `content_key` that may be given again at `now`: under the
/// current audience key generation `key_id`, with [`REUSE_MARGIN`] left.
pub fn reusable(
    conn: &Connection,
    content_key: &[u8],
    key_id: u32,
    now: i64,
) -> Result<Option<Lent>, StorageError> {
    let lent = conn
        .query_row(
            "SELECT content_key, publication, book_key, key_id, format_version, title,
                    authors, created_at, expires_at
             FROM hub_lent WHERE content_key = ?1",
            [content_key],
            |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, u32>(3)?,
                    r.get::<_, u16>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            },
        )
        .optional()?;
    let Some((
        content_key,
        publication,
        book_key,
        id,
        format_version,
        title,
        authors,
        created_at,
        expires_at,
    )) = lent
    else {
        return Ok(None);
    };
    let (Ok(publication), Ok(book_key)) = (
        <[u8; 16]>::try_from(publication),
        <[u8; 32]>::try_from(book_key),
    ) else {
        return Ok(None);
    };
    Ok(
        (id == key_id && expires_at >= now + REUSE_MARGIN).then(|| Lent {
            content_key,
            publication: PublicationId::new(publication),
            book_key,
            key_id: id,
            format_version,
            title,
            authors,
            created_at,
            expires_at,
        }),
    )
}

/// Keeps `lent` as the book's copy on the hub (an older one is forgotten: it goes by
/// itself), and forgets copies gone at `now`.
pub fn keep(conn: &Connection, lent: &Lent, now: i64) -> Result<(), StorageError> {
    conn.execute("DELETE FROM hub_lent WHERE expires_at <= ?1", [now])?;
    conn.execute(
        "INSERT OR REPLACE INTO hub_lent (content_key, publication, book_key, key_id,
                                          format_version, title, authors, created_at,
                                          expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            lent.content_key,
            lent.publication.as_bytes().as_slice(),
            lent.book_key.as_slice(),
            lent.key_id,
            lent.format_version,
            lent.title,
            lent.authors,
            lent.created_at,
            lent.expires_at,
        ],
    )?;
    Ok(())
}

/// The shared copies on the hub at `now` (title, authors, when each goes), the
/// soonest gone first.
pub fn on_hub(conn: &Connection, now: i64) -> Result<Vec<(String, String, i64)>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT title, authors, expires_at FROM hub_lent WHERE expires_at > ?1
         ORDER BY expires_at, title",
    )?;
    let rows = stmt.query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Forgets the copy of the book with `content_key` (the hub no longer has it).
pub fn forget(conn: &Connection, content_key: &[u8]) -> Result<(), StorageError> {
    conn.execute("DELETE FROM hub_lent WHERE content_key = ?1", [content_key])?;
    Ok(())
}

/// The manifest header of shared copy `id` of `library`: its book key sealed under
/// generation `key_id` of the audience key, as a record of kind
/// [`AUDIENCE_BOOK_KEY_KIND`] with the publication id (hex) as its id.
pub fn audience_header(
    library: &AccountId,
    key_id: u32,
    audience_key: &[u8; 32],
    id: &PublicationId,
    book_key: &BookKey,
) -> Result<Vec<u8>, getrandom::Error> {
    let sealed = seal_record(
        &AccountKey::new(*audience_key),
        AUDIENCE_BOOK_KEY_KIND,
        &id.to_string(),
        book_key.as_bytes(),
    )?;
    Ok(KeyHeader {
        library: library.to_string(),
        key_scope: AUDIENCE_SCOPE.to_owned(),
        key_owner: library.to_string(),
        key_id,
        book_key: URL_SAFE_NO_PAD.encode(sealed),
    }
    .encode())
}

/// A message to the person behind a grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outgoing {
    /// The request was taken up.
    Seen,
    /// The book cannot be shared, for this reason.
    Refused(&'static str),
    /// The copy.
    Book(Box<Lent>),
}

/// What became of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// Written into the person's account.
    Written,
    /// The person cannot be written to (they left, their account went, the token
    /// expired): the reconciliation ends the grant.
    Unreachable,
    /// The person's own hub, another one, does not answer: the request waits.
    Later,
}

/// The record id in the person's account of message `outgoing` about request
/// `request`: the request's own id for a receipt, `<request>_b` for the book; `None`
/// when that is longer than the hub takes (128 characters).
pub fn reply_id(request: &str, outgoing: &Outgoing) -> Option<String> {
    let id = match outgoing {
        Outgoing::Book(_) => format!("{request}_b"),
        Outgoing::Seen | Outgoing::Refused(_) => request.to_owned(),
    };
    (id.len() <= 128).then_some(id)
}

/// Sends `outgoing` about `asked` to the person under their grant, through the reply
/// token, under [`reply_id`]. Runs blocking HTTP.
pub fn send(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    asked: &Asked,
    outgoing: &Outgoing,
    now: i64,
) -> Result<Sent, SyncError> {
    let account = asked.account.to_string();
    let Some(book) = asked.request.as_ref().map(|r| r.book.clone()) else {
        return Ok(Sent::Unreachable);
    };
    let Some(record_id) = reply_id(&asked.record_id, outgoing) else {
        return Ok(Sent::Unreachable);
    };
    let grant: Option<(Vec<u8>, String, i64, Option<String>)> = userdata
        .lock()
        .query_row(
            "SELECT grant_key, reply_token, n, hub FROM hub_grants
             WHERE account = ?1 AND state = 'granted'",
            [&account],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((grant_key, reply_token, n, hub)) = grant else {
        return Ok(Sent::Unreachable);
    };
    let Ok(grant_key) = <[u8; 32]>::try_from(grant_key) else {
        return Ok(Sent::Unreachable);
    };
    let hub = hub.as_deref();
    if elsewhere::waits(&userdata.lock(), hub, &account, now)? {
        return Ok(Sent::Later);
    }
    let n = n + 1;
    let message = match outgoing {
        Outgoing::Seen | Outgoing::Refused(_) => Message::receipt(
            n as u64,
            now,
            &Receipt {
                request: asked.record_id.clone(),
                book,
                state: if matches!(outgoing, Outgoing::Seen) {
                    SEEN
                } else {
                    REFUSED
                }
                .to_owned(),
                reason: match outgoing {
                    Outgoing::Refused(reason) => Some((*reason).to_owned()),
                    _ => None,
                },
            },
        ),
        Outgoing::Book(lent) => Message::lent_book(
            n as u64,
            now,
            &LentBook {
                request: asked.record_id.clone(),
                book,
                publication: lent.publication.to_string(),
                book_key: URL_SAFE_NO_PAD.encode(lent.book_key),
                content_key: URL_SAFE_NO_PAD.encode(&lent.content_key),
                format_version: lent.format_version,
                title: book_text(&lent.title),
                authors: book_text(&lent.authors),
                expires_at: lent.expires_at,
            },
        ),
    };
    // A request id that breaks the policy cannot be answered.
    let Some(message) = message else {
        return Ok(Sent::Unreachable);
    };
    // The number is kept first: never two messages with one number.
    userdata.lock().execute(
        "UPDATE hub_grants SET n = ?2 WHERE account = ?1",
        params![account, n],
    )?;
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(super::ClientError::from)?;
    let sealed = core::seal_message(
        &grant_key,
        &elsewhere::bound(library, &asked.account, hub).ends(),
        &message,
        nonce,
    );
    match client.reply_write(&reply_token, &record_id, &sealed) {
        Ok(()) => {
            elsewhere::came_through(&userdata.lock(), hub, &account)?;
            Ok(Sent::Written)
        }
        Err(e) if elsewhere::holds_up(hub, &e) => {
            elsewhere::failed(&userdata.lock(), hub, &account, &e, now)?;
            Ok(Sent::Later)
        }
        Err(e)
            if e.status()
                .is_some_and(|s| (400..500).contains(&s) && s != 429) =>
        {
            // Gone (401), or no room in their account: the reconciliation ends a
            // grant whose token is gone.
            Ok(Sent::Unreachable)
        }
        Err(e) => Err(e.into()),
    }
}

/// What the automatic letter about a book request says (V3 Phase 55).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Told {
    /// What every letter says about the library.
    pub says: auto_letters::Library,
    /// The book's title, if it is shown to other libraries now.
    pub title: Option<String>,
    /// When the shared copy goes.
    pub until: Option<i64>,
}

/// Deletes the request on the hub and records `outcome` here, with the automatic
/// letter **Book sent** (`shared`) or **Cannot share** (one of the refusals' reasons);
/// a request dropped, or a person gone, gets none.
pub fn finish(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    asked: &Asked,
    outcome: &str,
    told: &Told,
    now: i64,
) -> Result<(), SyncError> {
    client.delete_mailbox(&library.token, std::slice::from_ref(&asked.record_id))?;
    let event = match outcome {
        "shared" => Some(Event::BookSent),
        _ if core::SHARE_REFUSALS.contains(&outcome) => Some(Event::CannotShare),
        _ => None,
    };
    let conn = userdata.lock();
    let tx = conn.unchecked_transaction().map_err(StorageError::from)?;
    record(&tx, asked, outcome, now)?;
    if let Some(event) = event
        && let Some(to) = auto_letters::granted(&tx, &asked.account.to_string())?
    {
        let until = told.until.map(auto_letters::iso_day);
        let values = Values {
            book: auto_letters::book_text(told.title.as_deref()),
            until: until
                .and_then(|day| auto_letters::date_words(&day))
                .unwrap_or_default(),
            reason: auto_letters::reason_text(outcome).to_owned(),
            ..told.says.values(&to.name)
        };
        let reference = &asked.record_id;
        auto_letters::queue(&tx, &told.says, event, reference, &to, &values, now)?;
    }
    tx.commit().map_err(StorageError::from)?;
    Ok(())
}
