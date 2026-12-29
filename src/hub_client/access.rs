//! Access to this library's catalog for people of other libraries (V3 Phase 50,
//! concept section 4; formats in [`shelfgauge_core::access`], the hub's side in
//! `src/hub/mailbox.rs`).
//!
//! A request arrives in the library's mailbox ([`super::mailbox`]) and waits there
//! (`hub_mailbox`) for the admin's decision on **Dashboard → Readers from other
//! libraries**. A click only records the decision ([`decide`], [`remove_access`],
//! [`unblock`]); [`carry_out`] runs it in the library's next round, each step safe to
//! repeat after a crash or an outage:
//!
//! - **Allow:** a grant key and a read token are made (`hub_grants`, state
//!   `allowing`), the read token registered on the hub, the answer `granted` written
//!   through the requester's reply token (the client id is the request's id, so a
//!   resend overwrites it), the reply token kept for the hub's `grant_reply_days`,
//!   the request deleted: `granted`. A request from someone granted already replaces
//!   the old grant (its tokens released and deleted first).
//! - **Decline:** the answer `declined`, the reply token released, the request
//!   deleted. **Block** is a decline (the person learns of the block at their next
//!   request) and the hub's block.
//! - **Remove access:** a message `removed` under the grant key (a `401` is ignored:
//!   the person may have left), the reply token released, the read token deleted.
//!
//! **Access and books are two rights** (V3 Phase 56.4): a grant says who gave it
//! ([`Origin`]) and whether the person may ask for books ([`allow_books`], checked by
//! [`super::sharing::plan`]). A person whose access was removed, or whose request was
//! declined or blocked, is remembered ([`waits_for_admin`]) until an admin's Allow is
//! carried out.
//!
//! **Trusted libraries** (`hub_trusted`, by the library's id): a round looks at each
//! request once, when it first has it ([`screen`]), and decides by itself for people of a
//! trusted library, at its [`Level`], and in the **Automatic** mode ([`automatic`]) for
//! everyone else, the catalog only, up to the [`Caps`]; every other request is left to an
//! admin (`hub_mailbox.origin`), also when a rule for it comes later.
//!
//! An Allow the hub has no room for (its `max_grants`) goes back to the admin undecided,
//! and the round goes on: removals make room.
//!
//! Each step may write an automatic letter beside its answer (V3 Phase 55,
//! [`super::auto_letters`]): **Request received** for a request waiting undecided,
//! **Access granted**, and before the reply token is released **Declined** (not for a
//! block) and **Access removed**.
//!
//! A `401` on the answer (the person cancelled, the request expired) drops the
//! decision and the read token. Requests are handled by their content: a request with
//! a one-time key answered before (`hub_answered`) is deleted unanswered.
//!
//! **Reconciliation** ([`reconcile`], every few hours and after any work): the hub's
//! list of reply tokens given to the library is read first, then the mailbox pulled,
//! then every token the library holds no grant or request for is released, and every
//! read token it holds no grant for deleted (a library restored from an old copy, a
//! withdrawal during a decision, a crash). A granted person whose reply token is gone
//! (their account deleted, they left, the token expired) loses the grant; tokens
//! running out within [`RENEW_DAYS`] are kept again.
//!
//! **People of other hubs** (V3 Phase 58.1, [`super::elsewhere`]) are kept by their
//! network id, with their hub and their id there; the library of another hub is trusted by
//! its network id too, and the Automatic mode is for the own hub only: the other hub says
//! who its people are, so the cap of everyone else would be the only limit. Their reply
//! tokens lie on their hub: kept again every [`KEEP_ELSEWHERE_DAYS`], so that an account
//! deleted there ends the grant here. While their hub does not answer, what is for them
//! waits ([`super::elsewhere::waits`]); a block and a removal do not.
//!
//! Never logged: tokens, keys, addresses, names, messages.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};
use shelfgauge_core::access::{
    self as core, Answer, DECLINED, GRANTED, Grant, Message, REMOVED, Request, token_hash,
    token_text,
};

use super::HubClient;
use super::auto_letters::{self, Event, Recipient};
use super::elsewhere;
use super::letters;
use super::mailbox;
use super::store::HubLibrary;
use super::sync::SyncError;
use crate::annotations::store::UserData;
use crate::hub::AccountId;
use crate::storage::StorageError;

/// Days before its expiry a granted reply token is kept again.
pub const RENEW_DAYS: i64 = 30;

/// Days after which a reply token of a person of another hub is kept again: the look
/// whether it is still there.
pub const KEEP_ELSEWHERE_DAYS: i64 = 3;

/// Days an answered request's one-time key is remembered: the longest a request can
/// wait on any hub (`[lending] access_request_days` is at most 365).
pub const ANSWERED_KEEP_DAYS: i64 = 365;

/// Seconds between two reconciliations when nothing else happened.
pub const RECONCILE_EVERY: i64 = 6 * 3600;

const DAY: i64 = 86_400;

/// Reply tokens kept in one call (the hub takes 500).
const KEEP_AT_ONCE: usize = 200;

/// The admin's decision on a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Grant access.
    Allow,
    /// Decline.
    Decline,
    /// Decline and refuse the account's next requests.
    Block,
}

impl Decision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Decline => "decline",
            Self::Block => "block",
        }
    }

    /// The decision named `name` (`allow`, `decline`, `block`).
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "allow" => Some(Self::Allow),
            "decline" => Some(Self::Decline),
            "block" => Some(Self::Block),
            _ => None,
        }
    }
}

/// What the people of a trusted library get (V3 Phase 56.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// The catalog; books after [`allow_books`].
    Catalog,
    /// The catalog and books.
    Books,
}

impl Level {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Books => "books",
        }
    }

    /// The level named `name` (`catalog`, `books`).
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "catalog" => Some(Self::Catalog),
            "books" => Some(Self::Books),
            _ => None,
        }
    }
}

/// A trusted library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedRow {
    /// The library (public id; network id of one of another hub).
    pub library: AccountId,
    /// Its handle when it was trusted, `handle@hub` of one of another hub.
    pub handle: String,
    /// What its people get.
    pub level: Level,
    /// Since when.
    pub since: i64,
    /// How many have access because of it now.
    pub grants: usize,
}

/// Who gave a person access (V3 Phase 56.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// An admin, on the request.
    Manual,
    /// The library: the person's library is trusted.
    Trusted,
    /// The library: it gives its catalog to anyone who asks.
    Automatic,
}

impl Origin {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Trusted => "trusted",
            Self::Automatic => "automatic",
        }
    }

    /// The origin stored as `name` (`manual`, `trusted`, `automatic`).
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "manual" => Some(Self::Manual),
            "trusted" => Some(Self::Trusted),
            "automatic" => Some(Self::Automatic),
            _ => None,
        }
    }
}

/// A request waiting for the admin, as the page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingRequest {
    /// The request's record id.
    pub record_id: String,
    /// The requester's account (public id).
    pub account: AccountId,
    /// The requester's address as the hub stamped it.
    pub address: String,
    /// The name they gave.
    pub name: String,
    /// What they wrote.
    pub message: Option<String>,
    /// When it was written.
    pub created_at: i64,
    /// When it expires unanswered.
    pub expires_at: i64,
    /// The decision taken and not yet carried out.
    pub decision: Option<Decision>,
    /// Whether the account has access already (Allow replaces the grant).
    pub has_access: bool,
    /// The requester's library (public id).
    pub library: AccountId,
    /// Whether that library is trusted (the request waits all the same).
    pub trusted: bool,
    /// Whether an admin removed, declined or blocked them before ([`waits_for_admin`]).
    pub turned_away: bool,
    /// Whether they are of another hub (their address then names it).
    pub elsewhere: bool,
}

/// A person granted access (or being granted, or losing it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRow {
    /// The account (public id).
    pub account: AccountId,
    /// Their library (public id).
    pub library: AccountId,
    /// The address at the request.
    pub address: String,
    /// The name they gave.
    pub name: String,
    /// `allowing`, `granted` or `removing`.
    pub state: String,
    /// Since when (`None` while allowing).
    pub granted_at: Option<i64>,
    /// Who gave it.
    pub origin: Origin,
    /// Whether they may ask for books too.
    pub books: bool,
}

/// An account the library blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRow {
    /// The account (public id).
    pub account: AccountId,
    /// The address at the block.
    pub address: String,
    /// `blocked` or `unblocking`.
    pub state: String,
    /// Since when.
    pub created_at: i64,
}

fn account_id(text: String) -> rusqlite::Result<AccountId> {
    text.parse::<AccountId>().map_err(|_| {
        rusqlite::Error::InvalidColumnType(0, "account id".into(), rusqlite::types::Type::Text)
    })
}

/// The requests waiting at `now`, oldest first (a request that is not readable is left
/// out; the next round deletes it).
pub fn waiting(conn: &Connection, now: i64) -> Result<Vec<WaitingRequest>, StorageError> {
    let granted: HashSet<String> = {
        let mut stmt = conn.prepare("SELECT account FROM hub_grants WHERE state = 'granted'")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut stmt = conn.prepare(
        "SELECT record_id, sender_account, sender_address, plain, created_at, expires_at,
                decision, sender_library,
                EXISTS (SELECT 1 FROM hub_trusted WHERE library = sender_library),
                EXISTS (SELECT 1 FROM hub_removed WHERE account = sender_account),
                hub IS NOT NULL
         FROM hub_mailbox WHERE kind = ?1 AND expires_at > ?2 ORDER BY created_at, record_id",
    )?;
    let rows = stmt.query_map(
        params![shelfgauge_core::mailbox::ACCESS_REQUEST, now],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<String>>(6)?,
                (r.get::<_, String>(7)?, r.get(8)?, r.get(9)?, r.get(10)?),
            ))
        },
    )?;
    let mut list = Vec::new();
    for row in rows {
        let (record_id, account, address, plain, created_at, expires_at, decision, from) = row?;
        let (library, trusted, turned_away, elsewhere) = from;
        let Ok(request) = core::read_plain_request(&plain) else {
            continue;
        };
        let has_access = granted.contains(&account);
        list.push(WaitingRequest {
            record_id,
            account: account_id(account)?,
            address,
            name: request.name,
            message: request.message,
            created_at,
            expires_at,
            decision: decision.as_deref().and_then(Decision::from_name),
            has_access,
            library: account_id(library)?,
            trusted,
            turned_away,
            elsewhere,
        });
    }
    Ok(list)
}

/// Records `decision` on the waiting request `record_id`; whether there was one. A Decline
/// or a Block holds from now on, also while the person's hub does not take the answer:
/// access on its way ([`remove_access`]) ends, and their next request waits for an admin.
pub fn decide(
    conn: &Connection,
    record_id: &str,
    decision: Decision,
) -> Result<bool, StorageError> {
    let tx = conn.unchecked_transaction()?;
    let found = tx.execute(
        "UPDATE hub_mailbox SET decision = ?2, origin = 'manual'
         WHERE record_id = ?1 AND kind = ?3",
        params![
            record_id,
            decision.as_str(),
            shelfgauge_core::mailbox::ACCESS_REQUEST
        ],
    )? > 0;
    if found && decision != Decision::Allow {
        tx.execute(
            "UPDATE hub_grants SET state = 'removing'
             WHERE request_id = ?1 AND state = 'allowing'",
            [record_id],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO hub_removed (account, address, reason, at)
             SELECT sender_account, sender_address, ?2, unixepoch() FROM hub_mailbox
             WHERE record_id = ?1",
            params![
                record_id,
                if decision == Decision::Block {
                    "blocked"
                } else {
                    "declined"
                }
            ],
        )?;
    }
    tx.commit()?;
    Ok(found)
}

/// The library's address in the address `name.handle` kept with a record: its handle, or
/// `handle@hub` for `name.handle@hub`.
fn library_of(address: &str) -> String {
    let (local, hub) = match address.split_once('@') {
        Some((local, hub)) => (local, Some(hub)),
        None => (address, None),
    };
    let handle = local.rsplit('.').next().unwrap_or(local);
    match hub {
        Some(hub) => format!("{handle}@{hub}"),
        None => handle.to_owned(),
    }
}

/// Trusts `library` (its handle for the page) at `level` from `now` on; trusted already,
/// only its level changes. Requests a round has seen before stay with the admin.
pub fn trust(
    conn: &Connection,
    library: &AccountId,
    handle: &str,
    level: Level,
    now: i64,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO hub_trusted (library, address, level, since) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (library) DO UPDATE SET level = excluded.level",
        params![library.to_string(), handle, level.as_str(), now],
    )?;
    Ok(())
}

/// Trusts the library of the person who wrote the undecided request `record_id`, and
/// allows that request at `level` (the admin saw it, so whatever was decided about the
/// person before and the cap do not hold it). The library's handle; `None` without such a
/// request.
pub fn trust_request(
    conn: &Connection,
    record_id: &str,
    level: Level,
    now: i64,
) -> Result<Option<String>, StorageError> {
    let tx = conn.unchecked_transaction()?;
    let sender: Option<(String, String)> = tx
        .query_row(
            "UPDATE hub_mailbox SET decision = 'allow', origin = 'trusted'
             WHERE record_id = ?1 AND kind = ?2 AND decision IS NULL
             RETURNING sender_library, sender_address",
            params![record_id, shelfgauge_core::mailbox::ACCESS_REQUEST],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((library, address)) = sender else {
        return Ok(None);
    };
    let handle = library_of(&address);
    trust(&tx, &account_id(library)?, &handle, level, now)?;
    tx.commit()?;
    Ok(Some(handle))
}

/// Trusts the library of `account`, who has access (their own stays as it is). The
/// library's handle; `None` when they have none.
pub fn trust_reader(
    conn: &Connection,
    account: &AccountId,
    level: Level,
    now: i64,
) -> Result<Option<String>, StorageError> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT sender_library, address FROM hub_grants WHERE account = ?1",
            [account.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((library, address)) = row else {
        return Ok(None);
    };
    let handle = library_of(&address);
    trust(conn, &account_id(library)?, &handle, level, now)?;
    Ok(Some(handle))
}

/// The trusted libraries, by handle.
pub fn trusted(conn: &Connection) -> Result<Vec<TrustedRow>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT library, address, level, since,
                (SELECT count(*) FROM hub_grants
                 WHERE sender_library = library AND origin = 'trusted')
         FROM hub_trusted ORDER BY address, library",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TrustedRow {
            library: account_id(r.get(0)?)?,
            handle: r.get(1)?,
            level: Level::from_name(&r.get::<_, String>(2)?).unwrap_or(Level::Catalog),
            since: r.get(3)?,
            grants: r.get::<_, i64>(4)? as usize,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Changes what the people of the trusted `library` get from now on; with `existing`
/// also of those who have access because of it. Its handle; `None` when not trusted.
pub fn set_level(
    conn: &Connection,
    library: &AccountId,
    level: Level,
    existing: bool,
) -> Result<Option<String>, StorageError> {
    let library = library.to_string();
    let tx = conn.unchecked_transaction()?;
    let handle: Option<String> = tx
        .query_row(
            "UPDATE hub_trusted SET level = ?2 WHERE library = ?1 RETURNING address",
            params![library, level.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    if existing && handle.is_some() {
        tx.execute(
            "UPDATE hub_grants SET books = ?2 WHERE sender_library = ?1 AND origin = 'trusted'",
            params![library, level == Level::Books],
        )?;
    }
    tx.commit()?;
    Ok(handle)
}

/// Ends the trust in `library`: its people's next requests go as anyone's; with `remove`
/// the access given because of it is removed too ([`remove_access`]). A request allowed
/// because of it that no round has carried out goes back to the admin. Its handle; `None`
/// when not trusted.
pub fn end_trust(
    conn: &Connection,
    library: &AccountId,
    remove: bool,
) -> Result<Option<String>, StorageError> {
    let library = library.to_string();
    let tx = conn.unchecked_transaction()?;
    let handle: Option<String> = tx
        .query_row(
            "DELETE FROM hub_trusted WHERE library = ?1 RETURNING address",
            [&library],
            |r| r.get(0),
        )
        .optional()?;
    if remove && handle.is_some() {
        let accounts: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT account FROM hub_grants WHERE sender_library = ?1 AND origin = 'trusted'",
            )?;
            let rows = stmt.query_map([&library], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        for account in accounts {
            remove_access(&tx, &account_id(account)?)?;
        }
    }
    if handle.is_some() {
        tx.execute(
            "UPDATE hub_mailbox SET decision = NULL, origin = 'manual'
             WHERE sender_library = ?1 AND decision = 'allow' AND origin = 'trusted'
               AND NOT EXISTS (SELECT 1 FROM hub_grants WHERE request_id = record_id)",
            [&library],
        )?;
    }
    tx.commit()?;
    Ok(handle)
}

/// How many people get access without an admin (V3 Phase 56.4), counted over the access
/// given that way and still there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Of each trusted library.
    pub trusted: u32,
    /// Of everyone else, in the Automatic mode.
    pub others: u32,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            trusted: 50,
            others: 200,
        }
    }
}

/// The caps of the library.
pub fn caps(conn: &Connection) -> Result<Caps, StorageError> {
    Ok(conn
        .query_row(
            "SELECT trusted_cap, others_cap FROM hub_card WHERE id = 1",
            [],
            |r| {
                Ok(Caps {
                    trusted: r.get(0)?,
                    others: r.get(1)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

/// Sets the caps. Access given already stays, also above a lower cap.
pub fn set_caps(conn: &Connection, caps: &Caps) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO hub_card (id, trusted_cap, others_cap) VALUES (1, ?1, ?2)
         ON CONFLICT (id) DO UPDATE SET trusted_cap = excluded.trusted_cap,
             others_cap = excluded.others_cap",
        params![caps.trusted, caps.others],
    )?;
    Ok(())
}

/// Whether the library gives its catalog, never its books, to anyone who asks: the
/// Automatic mode. Its card says `on_request` all the same.
pub fn automatic(conn: &Connection) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM hub_card
                        WHERE mode = ?1 AND automatic_since IS NOT NULL)",
        [shelfgauge_core::card::ON_REQUEST],
        |r| r.get(0),
    )?)
}

/// Turns the Automatic mode on, from `now`, with the card's mode `on_request`;
/// [`super::library_keys::set_card_mode`] ends it. Requests a round has seen before stay
/// with the admin.
pub fn set_automatic(conn: &Connection, now: i64) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO hub_card (id, mode, automatic_since) VALUES (1, ?1, ?2)
         ON CONFLICT (id) DO UPDATE SET mode = excluded.mode,
             automatic_since = coalesce(automatic_since, excluded.automatic_since)",
        params![shelfgauge_core::card::ON_REQUEST, now],
    )?;
    Ok(())
}

/// How many people but `account` have access given by `origin`, or are about to get it;
/// with `library` only its people.
fn given(
    conn: &Connection,
    origin: Origin,
    library: Option<&str>,
    account: &str,
) -> Result<i64, StorageError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM (
           SELECT account FROM hub_grants
           WHERE origin = ?1 AND (?2 IS NULL OR sender_library = ?2) AND account <> ?3
           UNION
           SELECT sender_account FROM hub_mailbox
           WHERE origin = ?1 AND decision = 'allow'
             AND (?2 IS NULL OR sender_library = ?2) AND sender_account <> ?3)",
        params![origin.as_str(), library, account],
        |r| r.get(0),
    )?)
}

/// Looks at the requests no round has seen yet, oldest first, and allows, unless
/// [`waits_for_admin`] and within the [`Caps`], those of people of trusted libraries and,
/// in the Automatic mode, of everyone else on the library's hub; leaves the rest to an admin. How many it
/// allowed.
pub fn screen(conn: &Connection, now: i64) -> Result<usize, StorageError> {
    let tx = conn.unchecked_transaction()?;
    let (caps, automatic) = (caps(&tx)?, automatic(&tx)?);
    let new: Vec<(String, String, String, bool)> = {
        let mut stmt = tx.prepare(
            "SELECT record_id, sender_account, sender_library, hub IS NOT NULL FROM hub_mailbox
             WHERE kind = ?1 AND expires_at > ?2 AND decision IS NULL AND origin IS NULL
             ORDER BY created_at, record_id",
        )?;
        let rows = stmt.query_map(
            params![shelfgauge_core::mailbox::ACCESS_REQUEST, now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        rows.collect::<Result<_, _>>()?
    };
    let mut allowed = 0;
    for (record_id, account, library, elsewhere) in new {
        let (turned_away, trusted): (bool, bool) = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM hub_removed WHERE account = ?1),
                    EXISTS (SELECT 1 FROM hub_trusted WHERE library = ?2)",
            [&account, &library],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // The rule for this person, the people it counts and its cap.
        let rule = if turned_away {
            None
        } else if trusted {
            Some((Origin::Trusted, Some(library.as_str()), caps.trusted))
        } else if automatic && !elsewhere {
            Some((Origin::Automatic, None, caps.others))
        } else {
            None
        };
        let by_rule = match rule {
            Some((origin, of, cap)) if given(&tx, origin, of, &account)? < i64::from(cap) => {
                allowed += 1;
                Some(origin)
            }
            _ => None,
        };
        tx.execute(
            "UPDATE hub_mailbox SET decision = ?2, origin = ?3 WHERE record_id = ?1",
            params![
                record_id,
                by_rule.map(|_| Decision::Allow.as_str()),
                by_rule.unwrap_or(Origin::Manual).as_str()
            ],
        )?;
    }
    tx.commit()?;
    Ok(allowed)
}

/// The people granted access (and those being granted or losing it), by address.
pub fn grants(conn: &Connection) -> Result<Vec<GrantRow>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT account, address, name, state, granted_at, origin, books, sender_library
         FROM hub_grants
         ORDER BY address, account",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(GrantRow {
            account: account_id(r.get(0)?)?,
            address: r.get(1)?,
            name: r.get(2)?,
            state: r.get(3)?,
            granted_at: r.get(4)?,
            origin: Origin::from_name(&r.get::<_, String>(5)?).unwrap_or(Origin::Manual),
            books: r.get(6)?,
            library: account_id(r.get(7)?)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Lets `account`, who has access to the catalog only, ask for books too: from now on,
/// nothing goes to the hub. Their address, `None` when there was nothing to allow.
pub fn allow_books(conn: &Connection, account: &AccountId) -> Result<Option<String>, StorageError> {
    Ok(conn
        .query_row(
            "UPDATE hub_grants SET books = 1
             WHERE account = ?1 AND state = 'granted' AND books = 0 RETURNING address",
            [account.to_string()],
            |r| r.get(0),
        )
        .optional()?)
}

/// Whether a request of `account` waits for an admin whatever the library gives by
/// itself: their access was removed, or a request of theirs declined or blocked, and no
/// admin allowed one since.
pub fn waits_for_admin(conn: &Connection, account: &AccountId) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM hub_removed WHERE account = ?1)",
        [account.to_string()],
        |r| r.get(0),
    )?)
}

/// Marks the access of `account` to be removed at the next round, also one on its way
/// (their read token may work already); whether it had one. A request of theirs being
/// allowed is declined, and the next waits for an admin ([`waits_for_admin`]).
pub fn remove_access(conn: &Connection, account: &AccountId) -> Result<bool, StorageError> {
    conn.execute(
        "INSERT OR REPLACE INTO hub_removed (account, address, reason, at)
         SELECT account, address, 'removed', unixepoch() FROM hub_grants
         WHERE account = ?1 AND state <> 'removing'",
        [account.to_string()],
    )?;
    let had = conn.execute(
        "UPDATE hub_grants SET state = 'removing' WHERE account = ?1 AND state <> 'removing'",
        [account.to_string()],
    )? > 0;
    if had {
        conn.execute(
            "UPDATE hub_mailbox SET decision = 'decline', origin = 'manual'
             WHERE sender_account = ?1 AND decision = 'allow'",
            [account.to_string()],
        )?;
    }
    Ok(had)
}

/// The accounts the library blocks, newest first.
pub fn blocks(conn: &Connection) -> Result<Vec<BlockRow>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT account, address, state, created_at FROM hub_blocks
         ORDER BY created_at DESC, account",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(BlockRow {
            account: account_id(r.get(0)?)?,
            address: r.get(1)?,
            state: r.get(2)?,
            created_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Marks `account` to be unblocked at the next round; whether it was blocked.
pub fn unblock(conn: &Connection, account: &AccountId) -> Result<bool, StorageError> {
    // Blocked before removals were remembered (v30): the next request still waits.
    conn.execute(
        "INSERT OR IGNORE INTO hub_removed (account, address, reason, at)
         SELECT account, address, 'blocked', created_at FROM hub_blocks WHERE account = ?1",
        [account.to_string()],
    )?;
    Ok(conn.execute(
        "UPDATE hub_blocks SET state = 'unblocking' WHERE account = ?1",
        [account.to_string()],
    )? > 0)
}

/// Whether a round has something to carry out at `now`: a request no round has seen, a
/// decision, a removal, an unblock, a request answered before, or a reconciliation due.
pub fn has_work(conn: &Connection, now: i64) -> Result<bool, StorageError> {
    Ok(conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM hub_mailbox WHERE decision IS NOT NULL)
                 OR EXISTS (SELECT 1 FROM hub_mailbox
                            WHERE kind = ?3 AND origin IS NULL AND expires_at > ?2)
                 OR EXISTS (SELECT 1 FROM hub_grants WHERE state <> 'granted')
                 OR EXISTS (SELECT 1 FROM hub_blocks WHERE state = 'unblocking')
                 OR EXISTS (SELECT 1 FROM hub_library WHERE reconciled_at + ?1 <= ?2)",
            params![
                RECONCILE_EVERY,
                now,
                shelfgauge_core::mailbox::ACCESS_REQUEST
            ],
            |r| r.get(0),
        )
        .unwrap_or(false))
}

/// What [`carry_out`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Done {
    /// Requests granted.
    pub granted: usize,
    /// Requests declined (blocks included).
    pub declined: usize,
    /// Accounts blocked.
    pub blocked: usize,
    /// Accesses removed (by the admin, or ended on the hub).
    pub removed: usize,
    /// Requests dropped (withdrawn during a decision, answered before, unreadable).
    pub dropped: usize,
    /// Tokens released or deleted by the reconciliation.
    pub reconciled: usize,
}

fn random<const N: usize>() -> Result<[u8; N], SyncError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(super::ClientError::from)?;
    Ok(bytes)
}

/// A request kept in `hub_mailbox`, read for its answer.
struct Kept {
    record_id: String,
    account: String,
    sender_library: String,
    address: String,
    /// The requester's hub when it is another one, and their id there.
    elsewhere: Option<(String, AccountId)>,
    /// The request with its one-time key and the requester's id; `None` when it is
    /// not readable.
    request: Option<(Request, [u8; 32], AccountId)>,
    decision: Option<Decision>,
    /// Whose the decision is.
    origin: Origin,
}

impl Kept {
    /// The requester's hub when it is another one.
    fn hub(&self) -> Option<&str> {
        self.elsewhere.as_ref().map(|(hub, _)| hub.as_str())
    }

    /// The requester, as a letter reaches them.
    fn recipient(&self, request: &Request) -> Recipient {
        Recipient {
            account: self.account.clone(),
            library: self.sender_library.clone(),
            address: self.address.clone(),
            elsewhere: self.elsewhere.clone(),
            name: request.name.clone(),
        }
    }
}

/// A kept request's parts: the request, its one-time key, the requester.
fn readable(plain: &[u8], account: &str) -> Option<(Request, [u8; 32], AccountId)> {
    let request = core::read_plain_request(plain).ok()?;
    let one_time = request.one_time_key().ok()?;
    Some((request, one_time, account.parse().ok()?))
}

fn kept_requests(conn: &Connection, now: i64) -> Result<Vec<Kept>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT record_id, sender_account, sender_library, sender_address, plain, decision,
                origin, hub, hub_account
         FROM hub_mailbox WHERE kind = ?1 AND expires_at > ?2 ORDER BY created_at, record_id",
    )?;
    let rows = stmt.query_map(
        params![shelfgauge_core::mailbox::ACCESS_REQUEST, now],
        |r| {
            let account: String = r.get(1)?;
            Ok(Kept {
                record_id: r.get(0)?,
                request: readable(&r.get::<_, Vec<u8>>(4)?, &account),
                account,
                sender_library: r.get(2)?,
                address: r.get(3)?,
                elsewhere: elsewhere::of_row(r, 7)?,
                decision: r
                    .get::<_, Option<String>>(5)?
                    .as_deref()
                    .and_then(Decision::from_name),
                origin: r
                    .get::<_, Option<String>>(6)?
                    .as_deref()
                    .and_then(Origin::from_name)
                    .unwrap_or(Origin::Manual),
            })
        },
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn answered(conn: &Connection, one_time: &[u8]) -> Result<bool, StorageError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM hub_answered WHERE one_time = ?1",
            [one_time],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Deletes the handled request `record_id` on the hub and here, remembering its
/// one-time key.
fn finish(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    record_id: &str,
    one_time: Option<&[u8]>,
    now: i64,
) -> Result<(), SyncError> {
    client.delete_mailbox(&library.token, &[record_id.to_owned()])?;
    let conn = userdata.lock();
    conn.execute("DELETE FROM hub_mailbox WHERE record_id = ?1", [record_id])?;
    if let Some(one_time) = one_time {
        conn.execute(
            "INSERT OR IGNORE INTO hub_answered (one_time, answered_at) VALUES (?1, ?2)",
            params![one_time, now],
        )?;
    }
    Ok(())
}

/// A grant row as the round needs it.
struct GrantSecrets {
    account: String,
    /// The person's hub when it is another one.
    hub: Option<String>,
    /// When that hub last said that the reply token is there.
    kept_at: Option<i64>,
    request_id: String,
    grant_key: [u8; 32],
    read_token: String,
    reply_token: String,
    reply_expires: Option<i64>,
    n: i64,
    state: String,
    granted_at: Option<i64>,
    origin: Origin,
    books: bool,
}

/// The grants (with `state` only those in it; with `account` only its).
fn grant_secrets(
    conn: &Connection,
    state: Option<&str>,
    account: Option<&str>,
) -> Result<Vec<GrantSecrets>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT account, request_id, one_time, grant_key, read_token, reply_token,
                reply_expires, n, state, granted_at, origin, books, hub, kept_at
         FROM hub_grants
         WHERE (?1 IS NULL OR state = ?1) AND (?2 IS NULL OR account = ?2)
         ORDER BY account",
    )?;
    let rows = stmt.query_map(params![state, account], |r| {
        let key: Vec<u8> = r.get(3)?;
        Ok(GrantSecrets {
            account: r.get(0)?,
            request_id: r.get(1)?,
            grant_key: key.try_into().unwrap_or([0; 32]),
            read_token: r.get(4)?,
            reply_token: r.get(5)?,
            reply_expires: r.get(6)?,
            n: r.get(7)?,
            state: r.get(8)?,
            granted_at: r.get(9)?,
            origin: Origin::from_name(&r.get::<_, String>(10)?).unwrap_or(Origin::Manual),
            books: r.get(11)?,
            hub: r.get(12)?,
            kept_at: r.get(13)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Gives up a grant's tokens on the hub.
fn release(
    client: &HubClient,
    library: &HubLibrary,
    grant: &GrantSecrets,
) -> Result<(), SyncError> {
    client.release_reply_tokens(&library.token, &[token_hash(&grant.reply_token)])?;
    client.delete_read_token(&library.token, &token_hash(&grant.read_token))?;
    Ok(())
}

/// Whose the access given for `kept` is, and whether books go with it: an admin's Allow
/// gives both; one by the library's rules gives what the rule says, and takes nothing
/// from the access the person has (`old`).
fn rights(
    conn: &Connection,
    kept: &Kept,
    old: Option<&GrantSecrets>,
) -> Result<(Origin, bool), StorageError> {
    if kept.origin == Origin::Manual {
        return Ok((Origin::Manual, true));
    }
    let books = kept.origin == Origin::Trusted
        && conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM hub_trusted WHERE library = ?1 AND level = 'books')",
            [&kept.sender_library],
            |r| r.get(0),
        )?;
    Ok(match old.filter(|g| g.state == "granted") {
        Some(g) if g.origin == Origin::Manual => (Origin::Manual, g.books || books),
        Some(g) => (kept.origin, g.books || books),
        None => (kept.origin, books),
    })
}

/// Gives up a grant's tokens on the hub and forgets it here.
fn drop_grant(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    grant: &GrantSecrets,
) -> Result<(), SyncError> {
    release(client, library, grant)?;
    userdata.lock().execute(
        "DELETE FROM hub_grants WHERE account = ?1",
        [&grant.account],
    )?;
    Ok(())
}

/// Carries out an Allow of `kept` (its request read).
#[allow(clippy::too_many_arguments)]
fn allow(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    says: &auto_letters::Library,
    kept: &Kept,
    (request, one_time, requester): &(Request, [u8; 32], AccountId),
    now: i64,
    done: &mut Done,
) -> Result<(), SyncError> {
    let existing = grant_secrets(&userdata.lock(), None, Some(&kept.account))?
        .into_iter()
        .next();
    let grant = match existing {
        Some(g) if g.request_id == kept.record_id => g,
        other => {
            // Someone granted before asks again: the old grant goes first.
            if let Some(old) = &other {
                release(client, library, old)?;
            }
            let (grant_key, read_token) = (random::<32>()?, token_text(&random::<32>()?));
            let request_ = (*request).clone();
            let conn = userdata.lock();
            let (origin, books) = rights(&conn, kept, other.as_ref())?;
            // In the old one's place at once: what it gave is not lost in between.
            conn.execute(
                "INSERT OR REPLACE INTO hub_grants (account, sender_library, address, name,
                   message, request_id, one_time, grant_key, read_token, reply_token, state,
                   created_at, origin, books, hub, hub_account)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'allowing', ?11, ?12, ?13,
                   ?14, ?15)",
                params![
                    kept.account,
                    kept.sender_library,
                    kept.address,
                    request_.name,
                    request_.message,
                    kept.record_id,
                    one_time.as_slice(),
                    grant_key.as_slice(),
                    read_token,
                    request_.reply,
                    now,
                    origin.as_str(),
                    books,
                    kept.hub(),
                    kept.elsewhere.as_ref().map(|(_, id)| id.to_string()),
                ],
            )?;
            GrantSecrets {
                account: kept.account.clone(),
                hub: kept.hub().map(str::to_owned),
                kept_at: None,
                request_id: kept.record_id.clone(),
                grant_key,
                read_token,
                reply_token: request_.reply,
                reply_expires: None,
                n: 0,
                state: "allowing".into(),
                granted_at: None,
                origin,
                books,
            }
        }
    };
    match client.add_read_token(&library.token, &token_hash(&grant.read_token)) {
        Ok(()) => {}
        // The hub's `max_grants` (the round's removals have made what room they do): the
        // request goes back to the admin, and the round goes on.
        Err(e) if e.code() == Some("quota_exceeded") => {
            tracing::warn!("no access given: the hub takes no more readers for this library");
            let conn = userdata.lock();
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM hub_grants WHERE account = ?1",
                [&grant.account],
            )?;
            tx.execute(
                "UPDATE hub_mailbox SET decision = NULL, origin = 'manual'
                 WHERE record_id = ?1 AND decision = 'allow'",
                [&kept.record_id],
            )?;
            tx.commit()?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    }
    // The audience key generations the grant carries (V3 Phase 51): the first one is
    // made now if none exists.
    let audience = {
        let conn = userdata.lock();
        super::audience::ensure_key(&conn, now)?;
        super::audience::grant_keys(&conn)?
    };
    let audience_sent = audience.iter().map(|k| k.key_id).max().unwrap_or(0);
    let bound = elsewhere::bound(library, requester, kept.hub());
    let binding = bound.ends().about(&kept.record_id);
    let answer = Answer {
        answer: GRANTED.into(),
        at: now,
        grant: Some(Grant::new(&grant.grant_key, &grant.read_token, audience)),
    };
    let Ok(sealed) = core::seal_answer(one_time, &binding, &answer, random::<32>()?) else {
        // A one-time key nothing can be sealed to: no answer is possible.
        client.delete_read_token(&library.token, &token_hash(&grant.read_token))?;
        userdata.lock().execute(
            "DELETE FROM hub_grants WHERE account = ?1",
            [&grant.account],
        )?;
        finish(
            userdata,
            client,
            library,
            &kept.record_id,
            Some(one_time),
            now,
        )?;
        done.dropped += 1;
        return Ok(());
    };
    match client.reply_write(&grant.reply_token, &kept.record_id, &sealed) {
        Ok(()) => {}
        Err(e) if e.is_unauthorized() => {
            // The person cancelled, or the request expired: nothing to grant.
            client.delete_read_token(&library.token, &token_hash(&grant.read_token))?;
            userdata.lock().execute(
                "DELETE FROM hub_grants WHERE account = ?1",
                [&grant.account],
            )?;
            finish(
                userdata,
                client,
                library,
                &kept.record_id,
                Some(one_time),
                now,
            )?;
            done.dropped += 1;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    }
    let kept_tokens =
        client.keep_reply_tokens(&library.token, &[token_hash(&grant.reply_token)])?;
    let expires = kept_tokens.first().map(|t| t.expires_at);
    {
        let conn = userdata.lock();
        let tx = conn.unchecked_transaction()?;
        // Removed or declined while the answer was on its way: the next round ends it.
        let recalled = tx.execute(
            "UPDATE hub_grants SET state = 'removing' WHERE account = ?1
               AND (state = 'removing' OR EXISTS (SELECT 1 FROM hub_mailbox
                    WHERE record_id = ?2 AND decision IS NOT 'allow'))",
            params![grant.account, kept.record_id],
        )?;
        if recalled > 0 {
            tx.commit()?;
            return Ok(());
        }
        tx.execute(
            "UPDATE hub_grants SET state = 'granted', granted_at = coalesce(granted_at, ?2),
                 reply_expires = ?3, audience_sent = max(audience_sent, ?4),
                 kept_at = ?2
             WHERE account = ?1",
            params![grant.account, now, expires, audience_sent],
        )?;
        tx.execute(
            "DELETE FROM hub_removed WHERE account = ?1",
            [&kept.account],
        )?;
        let to = kept.recipient(request);
        let values = says.values(&to.name);
        auto_letters::queue(
            &tx,
            says,
            Event::Granted,
            &kept.record_id,
            &to,
            &values,
            now,
        )?;
        tx.commit()?;
    }
    finish(
        userdata,
        client,
        library,
        &kept.record_id,
        Some(one_time),
        now,
    )?;
    done.granted += 1;
    Ok(())
}

/// Carries out a Decline or a Block of `kept`.
#[allow(clippy::too_many_arguments)]
fn decline(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    says: &auto_letters::Library,
    kept: &Kept,
    (request, one_time, requester): &(Request, [u8; 32], AccountId),
    block: bool,
    now: i64,
    done: &mut Done,
) -> Result<(), SyncError> {
    let bound = elsewhere::bound(library, requester, kept.hub());
    let binding = bound.ends().about(&kept.record_id);
    let answer = Answer {
        answer: DECLINED.into(),
        at: now,
        grant: None,
    };
    // A block never waits for their hub.
    let silent = block && elsewhere::waits(&userdata.lock(), kept.hub(), &kept.account, now)?;
    // A one-time key nothing can be sealed to gets no answer; the rest still holds.
    if let Ok(sealed) = core::seal_answer(one_time, &binding, &answer, random::<32>()?)
        && !silent
    {
        match client.reply_write(&request.reply, &kept.record_id, &sealed) {
            Ok(()) => {}
            Err(e) if e.is_unauthorized() => {}
            Err(e) if block && elsewhere::holds_up(kept.hub(), &e) => {
                elsewhere::failed(&userdata.lock(), kept.hub(), &kept.account, &e, now)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    if !block {
        let to = kept.recipient(request);
        last_letter(
            userdata,
            client,
            library,
            says,
            Event::Declined,
            &kept.record_id,
            &to,
            now,
        )?;
    }
    client.release_reply_tokens(&library.token, &[token_hash(&request.reply)])?;
    if block {
        let there = kept.elsewhere.as_ref().map_or(requester, |(_, id)| id);
        match client.block(&library.token, there, kept.hub()) {
            Ok(()) => {}
            // The account is gone: nothing to block.
            Err(e) if e.status() == Some(404) => {}
            Err(e) => return Err(e.into()),
        }
        userdata.lock().execute(
            "INSERT OR REPLACE INTO hub_blocks (account, address, state, created_at, hub,
               hub_account)
             VALUES (?1, ?2, 'blocked', ?3, ?4, ?5)",
            params![
                kept.account,
                kept.address,
                now,
                kept.hub(),
                kept.elsewhere.as_ref().map(|(_, id)| id.to_string()),
            ],
        )?;
        done.blocked += 1;
    }
    // Their next request waits for an admin, after an Unblock too.
    userdata.lock().execute(
        "INSERT OR REPLACE INTO hub_removed (account, address, reason, at)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            kept.account,
            kept.address,
            if block { "blocked" } else { "declined" },
            now
        ],
    )?;
    finish(
        userdata,
        client,
        library,
        &kept.record_id,
        Some(one_time),
        now,
    )?;
    done.declined += 1;
    Ok(())
}

/// Writes `event` to `to` and sends it at once, while the hub still lets the library
/// write to them (the reply token is released next).
#[allow(clippy::too_many_arguments)]
fn last_letter(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    says: &auto_letters::Library,
    event: Event,
    reference: &str,
    to: &Recipient,
    now: i64,
) -> Result<(), SyncError> {
    {
        let conn = userdata.lock();
        let tx = conn.unchecked_transaction()?;
        let values = says.values(&to.name);
        auto_letters::queue(&tx, says, event, reference, to, &values, now)?;
        tx.commit()?;
    }
    letters::send_last(userdata, client, library, &to.account, now)?;
    Ok(())
}

/// Removes a grant marked `removing`: its read token first (reads stop at once,
/// even while the message cannot go: the hub down, or mail paused by its operator),
/// then the automatic letter and the message `removed`, then the reply token.
fn remove(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    says: &auto_letters::Library,
    grant: &GrantSecrets,
    now: i64,
) -> Result<(), SyncError> {
    client.delete_read_token(&library.token, &token_hash(&grant.read_token))?;
    // Still on its way: its request, declined now, is answered with the reply token (one
    // nobody needs any more goes with the reconciliation).
    if grant.granted_at.is_none() {
        userdata.lock().execute(
            "DELETE FROM hub_grants WHERE account = ?1",
            [&grant.account],
        )?;
        return Ok(());
    }
    {
        let Ok(requester) = grant.account.parse::<AccountId>() else {
            return drop_grant(userdata, client, library, grant);
        };
        // Before the message: a hub lost in between repeats this step, and the message
        // must not go twice.
        let to = auto_letters::granted(&userdata.lock(), &grant.account)?;
        if let Some(to) = to {
            let told = last_letter(
                userdata,
                client,
                library,
                says,
                Event::Removed,
                &grant.request_id,
                &to,
                now,
            );
            match told {
                // Their hub does not answer, and so does not hear the word below either.
                Err(SyncError::Client(e)) if grant.hub.is_some() && elsewhere::is_whole_hub(&e) => {
                    let hub = grant.hub.as_deref();
                    elsewhere::failed(&userdata.lock(), hub, &grant.account, &e, now)?;
                }
                told => told?,
            }
            letters::give_up(&userdata.lock(), &grant.account)?;
        }
        let n = grant.n + 1;
        let message = Message {
            kind: REMOVED.into(),
            n: n as u64,
            at: now,
            fields: Default::default(),
        };
        let hub = grant.hub.as_deref();
        // Their hub does not answer: removed without the word, which their next look at
        // the catalog gives them.
        if elsewhere::waits(&userdata.lock(), hub, &grant.account, now)? {
            return drop_grant(userdata, client, library, grant);
        }
        let bound = elsewhere::bound(library, &requester, hub);
        let sealed = core::seal_message(&grant.grant_key, &bound.ends(), &message, random::<12>()?);
        match client.reply_write(&grant.reply_token, &format!("m{n}"), &sealed) {
            Ok(()) => {
                userdata.lock().execute(
                    "UPDATE hub_grants SET n = ?2 WHERE account = ?1",
                    params![grant.account, n],
                )?;
            }
            Err(e) if elsewhere::holds_up(hub, &e) => {
                elsewhere::failed(&userdata.lock(), hub, &grant.account, &e, now)?;
            }
            // Gone already (left, deleted, expired), or no room: removed anyway.
            Err(e) if e.status().is_some_and(|s| (400..500).contains(&s)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    drop_grant(userdata, client, library, grant)
}

/// Carries out what the admin decided and what waits (see the module), then
/// reconciles when [`RECONCILE_EVERY`] passed or something was done; `says` is what the
/// automatic letters say about the library. Runs blocking HTTP; the database is locked
/// only between the calls.
pub fn carry_out(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    says: &auto_letters::Library,
    now: i64,
) -> Result<Done, SyncError> {
    let mut done = Done::default();
    userdata.lock().execute(
        "DELETE FROM hub_answered WHERE answered_at <= ?1",
        [now - ANSWERED_KEEP_DAYS * DAY],
    )?;
    auto_letters::sweep(&userdata.lock(), now)?;
    // Nobody was asked for there for long: forgotten.
    userdata.lock().execute(
        "DELETE FROM hub_waits WHERE until <= ?1",
        [now - RENEW_DAYS * DAY],
    )?;
    screen(&userdata.lock(), now)?;
    // Removals first: nothing a request waits for holds them up.
    let removing = grant_secrets(&userdata.lock(), Some("removing"), None)?;
    for grant in &removing {
        remove(userdata, client, library, says, grant, now)?;
        done.removed += 1;
    }
    let unblocking: Vec<(String, Option<(String, AccountId)>)> = {
        let conn = userdata.lock();
        let mut stmt = conn.prepare(
            "SELECT account, hub, hub_account FROM hub_blocks WHERE state = 'unblocking'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, elsewhere::of_row(r, 1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (account, there) in unblocking {
        if let Some((hub, id)) = &there {
            client.unblock(&library.token, id, Some(hub))?;
        } else if let Ok(id) = account.parse::<AccountId>() {
            client.unblock(&library.token, &id, None)?;
        }
        userdata
            .lock()
            .execute("DELETE FROM hub_blocks WHERE account = ?1", [&account])?;
    }
    let kept = kept_requests(&userdata.lock(), now)?;
    let mut waiting = 0;
    for k in &kept {
        let Some(request) = &k.request else {
            // Unreadable: deleted, nothing to answer to.
            finish(userdata, client, library, &k.record_id, None, now)?;
            done.dropped += 1;
            continue;
        };
        if answered(&userdata.lock(), &request.1)? {
            // A request answered before, come back (a replay, an id reused).
            finish(userdata, client, library, &k.record_id, None, now)?;
            done.dropped += 1;
            continue;
        }
        match k.decision {
            None => {
                let conn = userdata.lock();
                let tx = conn.unchecked_transaction()?;
                let to = k.recipient(&request.0);
                let values = says.values(&to.name);
                let event = Event::RequestReceived;
                auto_letters::queue(&tx, says, event, &k.record_id, &to, &values, now)?;
                tx.commit()?;
            }
            Some(decision) => {
                if decision != Decision::Block
                    && elsewhere::waits(&userdata.lock(), k.hub(), &k.account, now)?
                {
                    waiting += 1;
                    continue;
                }
                let carried = if decision == Decision::Allow {
                    allow(userdata, client, library, says, k, request, now, &mut done)
                } else {
                    let block = decision == Decision::Block;
                    decline(
                        userdata, client, library, says, k, request, block, now, &mut done,
                    )
                };
                match carried {
                    // Their hub does not answer: this person waits for a later round.
                    Err(SyncError::Client(e)) if elsewhere::holds_up(k.hub(), &e) => {
                        elsewhere::failed(&userdata.lock(), k.hub(), &k.account, &e, now)?;
                        waiting += 1;
                    }
                    Ok(()) if decision != Decision::Block => {
                        elsewhere::came_through(&userdata.lock(), k.hub(), &k.account)?;
                    }
                    carried => carried?,
                }
            }
        }
    }
    if waiting > 0 {
        tracing::info!(
            waiting,
            "answers wait: the hubs of these people do not answer"
        );
    }
    let last: i64 = userdata
        .lock()
        .query_row("SELECT reconciled_at FROM hub_library", [], |r| r.get(0))
        .unwrap_or(0);
    if done != Done::default() || now >= last + RECONCILE_EVERY {
        reconcile(userdata, client, library, now, &mut done)?;
    }
    Ok(done)
}

/// Compares the tokens on the hub with what the library holds (see the module).
pub fn reconcile(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    now: i64,
    done: &mut Done,
) -> Result<(), SyncError> {
    // The hub's list first: a token in it was given with a request the pull below
    // brings (or one withdrawn since, whose token is gone anyway).
    let given = client.reply_tokens(&library.token)?;
    mailbox::pull(userdata, client, library, now)?;
    let (grants, requests) = {
        let conn = userdata.lock();
        (
            grant_secrets(&conn, None, None)?,
            kept_requests(&conn, now)?,
        )
    };
    let waiting_ids: HashSet<&str> = requests.iter().map(|k| k.record_id.as_str()).collect();
    let mut known: HashSet<[u8; 32]> = (requests.iter())
        .filter_map(|k| k.request.as_ref())
        .map(|(r, _, _)| token_hash(&r.reply))
        .collect();
    let mut expiring: Vec<([u8; 32], &str)> = Vec::new();
    let given_hashes: HashSet<[u8; 32]> = given.iter().map(|t| t.hash).collect();
    for grant in &grants {
        let hash = token_hash(&grant.reply_token);
        let ended = match grant.state.as_str() {
            // Withdrawn while being granted.
            "allowing" => !waiting_ids.contains(grant.request_id.as_str()),
            "granted" => !given_hashes.contains(&hash),
            _ => false,
        };
        if ended {
            drop_grant(userdata, client, library, grant)?;
            done.removed += 1;
            continue;
        }
        known.insert(hash);
        let due = grant
            .reply_expires
            .is_none_or(|at| at < now + RENEW_DAYS * DAY)
            || grant.hub.is_some()
                && (grant.kept_at).is_none_or(|at| at <= now - KEEP_ELSEWHERE_DAYS * DAY);
        if grant.state == "granted" && due {
            expiring.push((hash, &grant.account));
        }
    }
    // Together, so that a silent hub is asked once, not once for each of its people.
    for some in expiring.chunks(KEEP_AT_ONCE) {
        let hashes: Vec<[u8; 32]> = some.iter().map(|(hash, _)| *hash).collect();
        let kept = client.keep_reply_tokens(&library.token, &hashes)?;
        let conn = userdata.lock();
        for (hash, account) in some {
            if let Some(t) = kept.iter().find(|t| t.hash == *hash) {
                conn.execute(
                    // A hub that gave no answer leaves the expiry as it was.
                    "UPDATE hub_grants SET reply_expires = ?2,
                         kept_at = CASE WHEN reply_expires IS ?2 THEN kept_at ELSE ?3 END
                     WHERE account = ?1",
                    params![account, t.expires_at, now],
                )?;
            }
        }
    }
    let unknown: Vec<[u8; 32]> = (given.iter())
        .map(|t| t.hash)
        .filter(|h| !known.contains(h))
        .collect();
    if !unknown.is_empty() {
        client.release_reply_tokens(&library.token, &unknown)?;
        done.reconciled += unknown.len();
    }
    let reads: HashSet<[u8; 32]> = (grant_secrets(&userdata.lock(), None, None)?.iter())
        .map(|g| token_hash(&g.read_token))
        .collect();
    for hash in client.read_tokens(&library.token)? {
        if !reads.contains(&hash) {
            client.delete_read_token(&library.token, &hash)?;
            done.reconciled += 1;
        }
    }
    userdata
        .lock()
        .execute("UPDATE hub_library SET reconciled_at = ?1", [now])?;
    Ok(())
}
