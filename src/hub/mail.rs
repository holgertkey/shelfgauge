//! Letters between people of the hub (V3 Phase 53, concept 3.3, decisions 11 and 17;
//! S10, S19, S21, S25, S28).
//!
//! - **Mail keys** (`mail_keys`): each account's public mail key with its generation
//!   (the personal key's), put by its devices ([`put_key`]); only a higher generation
//!   replaces it, so a device that missed a new generation cannot put the old key back.
//! - **Delivery** ([`deliver`]): a letter, sealed on the device to the recipient's
//!   current key, becomes a record of kind [`MAIL_KIND`] in the recipient's account,
//!   its id an HMAC of the sender and the letter's own id under the hub's secret (a
//!   resend writes nothing twice), with the hub's **stamp** beside it (`mail_stamps`:
//!   who sent it, as the hub knows it). The stamp is served only to the account's
//!   devices; the library's token never gets `mail` records (it would learn who writes
//!   to its people).
//! - **Who may write** (S10): the recipient's own library always; in `contacts` mode
//!   (`accounts.mail_from`) also the accounts in `mail_allow`, which holds those the
//!   person wrote to (added at the delivery) and those allowed by address. A block
//!   (`blocks.blocker_account`) refuses an account in any mode. A refused letter
//!   answers [`HubError::NotAllowed`] alike for both.
//! - **Letters to a library** go to its mailbox (kind `letter`, sealed to its mail
//!   key, [`super::mailbox`]); each one writes a **reply allowance**
//!   (`mail_allowances`) and renews the sender's others, and the library replies only
//!   within one ([`may_reply`], S28). Its **automatic letters** (V3 Phase 55) go only to
//!   who wrote to it or whose reply token it holds ([`may_write_auto`]): a request
//!   waiting, or access granted.
//! - **Group conversations** (V3 Phase 53.1, decision 20): the hub keeps no group.
//!   A member registers a **pass** at **Join** ([`add_pass`]: its SHA-256 in
//!   `mail_passes`, with no group id) and revokes it at **Leave** ([`revoke_pass`]);
//!   a group letter is delivered by the pass alone ([`deliver_by_pass`]), inside one
//!   library too, so a person who has not joined or has left gets none. A pass opens
//!   nobody to ordinary letters; a block and the sender library's probation hold over
//!   it. Passes go with the account and when its mail key starts a new generation.
//! - **People and libraries of other hubs** (V3 Phase 58.2, [`super::remote`]): their
//!   letters come stamped by their hub ([`Sender::Elsewhere`]). A person's are taken only
//!   in `contacts` mode and from who is allowed (`mail_allow_elsewhere`), a library's only
//!   by an account that wrote to it (`mail_awaited`) or whose reply token it holds: their
//!   hub's word that it may write is not enough. The stamp names the hub; its ids mean
//!   something only with it. Group conversations stay on one hub.
//! - **Books before mail** (S25): a letter is refused once the recipient's library
//!   stores `[mail] quota_percent` of its quota.
//!
//! Counts per day are in memory (the [`super::limits::WindowLimiter`]s of the hub
//! state). Never logged: addresses, letter ids, keys, who writes to whom.

use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::Sha256;

use super::config::HubConfig;
use super::mailbox::{self, Party};
use super::store::{self, DAY, QuotaRules, RecordChange};
use super::{AccountId, HubError};

/// The record kind of a delivered letter.
pub const MAIL_KIND: &str = "mail";

/// The mailbox kind of a letter to a library.
pub const LETTER_KIND: &str = shelfgauge_core::mailbox::LETTER;

/// `accounts.mail_from`: letters only from the own library.
pub const FROM_LIBRARY: &str = "library";

/// `accounts.mail_from`: letters also from the accounts allowed.
pub const FROM_CONTACTS: &str = "contacts";

/// An account's public mail key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailKey {
    /// The generation (the personal key's).
    pub generation: u32,
    /// The X25519 public key.
    pub public: [u8; 32],
}

/// Puts `key` as `account`'s mail key: a higher generation replaces the one held, the
/// same generation with the same key changes nothing; an older one, or the same
/// generation with another key, is refused.
pub fn put_key(conn: &Connection, account: i64, key: &MailKey, now: i64) -> Result<(), HubError> {
    if key.generation == 0 {
        return Err(HubError::BadRequest("generations start at 1"));
    }
    match key_of(conn, account)? {
        Some(held) if held.generation > key.generation => {
            Err(HubError::KeyChange("a newer mail key is held"))
        }
        Some(held) if held.generation == key.generation => {
            if held.public == key.public {
                Ok(())
            } else {
                Err(HubError::KeyChange(
                    "another key of this generation is held",
                ))
            }
        }
        held => {
            if held.is_some() {
                // A new personal key: the group secrets went with the old records, so
                // the passes go too and the starters invite again (Phase 53.1).
                conn.execute("DELETE FROM mail_passes WHERE account_id = ?1", [account])?;
            }
            conn.execute(
                "INSERT INTO mail_keys (account_id, generation, public, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (account_id) DO UPDATE SET generation = excluded.generation,
                   public = excluded.public, updated_at = excluded.updated_at",
                params![account, key.generation, key.public.as_slice(), now],
            )?;
            Ok(())
        }
    }
}

/// `account`'s mail key, if it has one.
pub fn key_of(conn: &Connection, account: i64) -> Result<Option<MailKey>, HubError> {
    let row: Option<(u32, Vec<u8>)> = conn
        .query_row(
            "SELECT generation, public FROM mail_keys WHERE account_id = ?1",
            [account],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(generation, public)| {
        Some(MailKey {
            generation,
            public: public.try_into().ok()?,
        })
    }))
}

/// A person of the hub as letters reach them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    /// The account's internal id.
    pub account: i64,
    /// The account's public id.
    pub public_id: AccountId,
    /// The library's internal id.
    pub library: i64,
    /// The library's public id.
    pub library_public: AccountId,
    /// The address, `name.handle`.
    pub address: String,
    /// Who may write to them ([`FROM_LIBRARY`] or [`FROM_CONTACTS`]).
    pub mail_from: String,
}

const PERSON: &str = "SELECT a.id, a.public_id, l.id, l.public_id, a.name, l.handle, a.mail_from
     FROM accounts a JOIN libraries l ON l.id = a.library_id
     WHERE a.state = 'active' AND l.state = 'active'";

fn person_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Person> {
    let (name, handle): (String, String) = (r.get(4)?, r.get(5)?);
    Ok(Person {
        account: r.get(0)?,
        public_id: AccountId::new(r.get(1)?),
        library: r.get(2)?,
        library_public: AccountId::new(r.get(3)?),
        address: format!("{name}.{handle}"),
        mail_from: r.get(6)?,
    })
}

/// The active person `name` of the active library `handle` (both normalized).
pub fn person(conn: &Connection, handle: &str, name: &str) -> Result<Option<Person>, HubError> {
    Ok(conn
        .query_row(
            &format!("{PERSON} AND l.handle = ?1 AND a.name = ?2"),
            params![handle, name],
            person_row,
        )
        .optional()?)
}

/// The active person with the public id `id`.
pub fn person_by_id(conn: &Connection, id: &AccountId) -> Result<Option<Person>, HubError> {
    Ok(conn
        .query_row(
            &format!("{PERSON} AND a.public_id = ?1"),
            [id.as_bytes()],
            person_row,
        )
        .optional()?)
}

/// The record id of letter `letter_id` from `sender` (a public id): HMAC-SHA256 under
/// the hub's secret, so a resend overwrites itself and two senders never collide.
pub fn record_id(hub_key: &[u8], sender: &AccountId, letter_id: &str) -> String {
    use base64::Engine as _;
    let mut mac = Hmac::<Sha256>::new_from_slice(hub_key).expect("HMAC takes any key");
    mac.update(b"shelfgauge mail id v1\0");
    mac.update(sender.as_bytes());
    mac.update(letter_id.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// Who sends a letter, as the hub stamps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sender {
    /// A person (the device's account).
    Person(Person),
    /// A library replying to a letter in its mailbox.
    Library {
        /// Its internal id.
        id: i64,
        /// Its public id.
        public_id: AccountId,
        /// Its handle (its address on this hub).
        handle: String,
        /// The generation of its mail key the letter is sealed with.
        generation: u32,
        /// Its public mail key of that generation.
        public: [u8; 32],
    },
    /// A person or a library of another hub (V3 Phase 58.2).
    Elsewhere {
        /// The hub's name.
        hub: String,
        /// Whether it is a library: its id is then both ids of the stamp, its handle the
        /// address.
        library: bool,
        /// Who, as that hub says.
        stamp: mailbox::Stamp,
    },
}

impl Sender {
    /// The id its letters are kept under: of another hub's sender the network id, so that
    /// no hub writes over a letter of another's.
    fn key(&self) -> AccountId {
        match self {
            Self::Person(p) => p.public_id,
            Self::Library { public_id, .. } => *public_id,
            Self::Elsewhere { hub, stamp, .. } => AccountId::new(
                shelfgauge_core::network::network_id(hub, stamp.account.as_bytes()),
            ),
        }
    }
}

/// The hub's stamp on a delivered letter, as a device pulls it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// The sender's hub when it is another one: the ids and the address are that hub's.
    pub hub: Option<String>,
    /// The letter's own id (bound in its sealing).
    pub letter_id: String,
    /// `person` or `library`.
    pub kind: String,
    /// The sender's public id (an account's or a library's).
    pub sender: AccountId,
    /// The sender's library's public id.
    pub library: AccountId,
    /// The sender's address at the delivery.
    pub address: String,
    /// The generation of the sender's mail key at the delivery.
    pub generation: u32,
    /// The sender's public mail key at the delivery (`None` for a stamp made before
    /// the hub's schema V14).
    pub public: Option<[u8; 32]>,
    /// When it was delivered.
    pub at: i64,
}

/// The stamp of the `mail` record `record_id` of `account`.
pub fn stamp(conn: &Connection, account: i64, record_id: &str) -> Result<Option<Stamp>, HubError> {
    Ok(conn
        .prepare_cached(
            "SELECT letter_id, sender_kind, sender, sender_library, sender_address,
                    sender_generation, created_at, sender_public, sender_hub
             FROM mail_stamps WHERE account_id = ?1 AND record_id = ?2",
        )?
        .query_row(params![account, record_id], |r| {
            Ok(Stamp {
                letter_id: r.get(0)?,
                kind: r.get(1)?,
                sender: AccountId::new(r.get(2)?),
                library: AccountId::new(r.get(3)?),
                address: r.get(4)?,
                generation: r.get(5)?,
                public: r
                    .get::<_, Option<Vec<u8>>>(7)?
                    .and_then(|p| p.try_into().ok()),
                at: r.get(6)?,
                hub: r.get(8)?,
            })
        })
        .optional()?)
}

/// What the day's counters allow this delivery (checked by the caller in memory).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// One more letter of the sender (and its library) today.
    pub letter: bool,
    /// One more new correspondent of the sender today.
    pub new_correspondent: bool,
}

/// A delivered letter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delivered {
    /// The recipient's account.
    pub account: i64,
    /// When it was delivered (the first time, for a resend).
    pub at: i64,
    /// Whether this delivery wrote it (not a resend of a letter still there).
    pub new: bool,
    /// Whether the recipient was a new correspondent of the sender.
    pub new_correspondent: bool,
}

fn blocked_by(tx: &Connection, blocker: i64, blocked: Party) -> Result<bool, HubError> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT 1 FROM blocks WHERE blocker_account = ?1 AND {} = ?2",
                blocked.blocked()
            ),
            params![blocker, blocked.id()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The table of those an account takes letters from that `other` stands in.
fn allow_table(other: Party) -> &'static str {
    other.pick("mail_allow", "mail_allow_elsewhere")
}

/// The table of a library's reply allowances that `sender` stands in.
fn allowance_table(sender: Party) -> &'static str {
    sender.pick("mail_allowances", "mail_allowances_elsewhere")
}

fn allows(tx: &Connection, account: i64, other: Party) -> Result<bool, HubError> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT 1 FROM {} WHERE account_id = ?1 AND allowed_account = ?2",
                allow_table(other)
            ),
            params![account, other.id()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Refuses one more account allowed by `account` past `[mail] max_allowed`.
fn room_to_allow(tx: &Connection, account: i64, config: &HubConfig) -> Result<(), HubError> {
    let max = u64::from(config.mail.max_allowed);
    let held = count_of(
        tx,
        "SELECT (SELECT count(*) FROM mail_allow WHERE account_id = ?1)
              + (SELECT count(*) FROM mail_allow_elsewhere WHERE account_id = ?1)",
        account,
    )?;
    if max > 0 && held >= max {
        return Err(HubError::Quota("accounts allowed"));
    }
    Ok(())
}

/// Puts `other` among those `account` takes letters from; whether it was not there.
fn add_allowed(tx: &Connection, account: i64, other: Party, now: i64) -> Result<bool, HubError> {
    Ok(tx.execute(
        &format!(
            "INSERT OR IGNORE INTO {} (account_id, allowed_account, created_at)
             VALUES (?1, ?2, ?3)",
            allow_table(other)
        ),
        params![account, other.id(), now],
    )? > 0)
}

fn count_of(tx: &Connection, sql: &str, account: i64) -> Result<u64, HubError> {
    Ok(tx.query_row(sql, [account], |r| r.get::<_, i64>(0))? as u64)
}

/// Whether `library` stores less than `[mail] quota_percent` of its quota with
/// `adding` more bytes (books before mail).
fn room_for_mail(
    tx: &Connection,
    library: i64,
    adding: usize,
    config: &HubConfig,
    now: i64,
) -> Result<bool, HubError> {
    let quotas = store::effective_quotas(tx, library, &QuotaRules::of(config), now)?;
    if quotas.max_bytes == 0 {
        return Ok(true);
    }
    let used = store::library_bytes(tx, library)? + adding as u64;
    Ok(u128::from(used) * 100
        <= u128::from(quotas.max_bytes) * u128::from(config.mail.quota_percent))
}

/// Delivers the letter `letter_id` (`data`: sealed to generation `generation` of the
/// recipient's mail key) from `sender` to `recipient` at `now`, within `budget`; the
/// letter as stored. A resend of a letter still there writes nothing (and is answered
/// also when the day's budget is spent).
#[allow(clippy::too_many_arguments)]
pub fn deliver(
    conn: &mut Connection,
    sender: &Sender,
    recipient: &Person,
    letter_id: &str,
    generation: u32,
    data: Vec<u8>,
    budget: Budget,
    config: &HubConfig,
    now: i64,
) -> Result<Delivered, HubError> {
    let tx = conn.transaction()?;
    let key = store::hub_key(&tx)?;
    let id = record_id(&key, &sender.key(), letter_id);
    if let Some(stamp) = stamp(&tx, recipient.account, &id)? {
        return Ok(Delivered {
            account: recipient.account,
            at: stamp.at,
            new: false,
            new_correspondent: false,
        });
    }
    if !budget.letter {
        return Err(HubError::MailLimit(std::time::Duration::ZERO));
    }
    let mut new_correspondent = false;
    match sender {
        Sender::Person(person) => {
            if person.account == recipient.account {
                return Err(HubError::BadRequest("a letter to oneself"));
            }
            let (from, to) = (Party::Here(person.account), Party::Here(recipient.account));
            let same_library = person.library == recipient.library;
            if !same_library {
                let standing = store::standing(&tx, person.library, &config.libraries)?
                    .ok_or(HubError::NotFound)?;
                if standing.in_probation(now) {
                    return Err(HubError::Probation);
                }
            }
            if blocked_by(&tx, recipient.account, from)? {
                return Err(HubError::NotAllowed);
            }
            if !same_library
                && !(recipient.mail_from == FROM_CONTACTS && allows(&tx, recipient.account, from)?)
            {
                return Err(HubError::NotAllowed);
            }
            new_correspondent = !same_library && !allows(&tx, person.account, to)?;
            if new_correspondent {
                if !budget.new_correspondent {
                    return Err(HubError::MailLimit(std::time::Duration::ZERO));
                }
                room_to_allow(&tx, person.account, config)?;
            }
        }
        Sender::Library { .. } => {}
        Sender::Elsewhere {
            library: true,
            stamp,
            ..
        } => {
            if !awaits(&tx, recipient.account, stamp, now)? {
                return Err(HubError::NoReplyAllowance);
            }
        }
        Sender::Elsewhere { stamp, .. } => {
            let from = mailbox::remote_account(&tx, stamp.peer, &stamp.account)?
                .ok_or(HubError::NotAllowed)?;
            if recipient.mail_from != FROM_CONTACTS
                || blocked_by(&tx, recipient.account, from)?
                || !allows(&tx, recipient.account, from)?
            {
                return Err(HubError::NotAllowed);
            }
            mailbox::note_remote(&tx, stamp, now)?;
        }
    }
    store_letter(
        &tx, sender, recipient, &id, letter_id, generation, data, config, now,
    )?;
    if let Sender::Person(p) = sender
        && new_correspondent
    {
        // The person wrote to them: their answer may come (S10).
        add_allowed(&tx, p.account, Party::Here(recipient.account), now)?;
    }
    tx.commit()?;
    Ok(Delivered {
        account: recipient.account,
        at: now,
        new: true,
        new_correspondent,
    })
}

/// Whether `account` takes letters of the library `stamp` names, of another hub, at
/// `now`: it wrote to it ([`await_letters`]), or gave it a reply token that is valid.
fn awaits(
    tx: &Connection,
    account: i64,
    stamp: &mailbox::Stamp,
    now: i64,
) -> Result<bool, HubError> {
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM mail_awaited
                        WHERE account_id = ?1 AND peer_id = ?2 AND library = ?3 AND until > ?4)
             OR EXISTS (SELECT 1 FROM reply_tokens
                        WHERE account_id = ?1 AND library_peer = ?2 AND remote_library = ?3
                          AND expires_at > ?4)",
        params![account, stamp.peer, stamp.account.as_bytes(), now],
        |r| r.get(0),
    )?)
}

/// `account` writes to the library `library` of the hub `peer`: its letters may come until
/// `until`. Whether it was not awaiting any.
pub fn await_letters(
    conn: &Connection,
    account: i64,
    peer: i64,
    library: &AccountId,
    until: i64,
) -> Result<bool, HubError> {
    let new = conn.execute(
        "INSERT OR IGNORE INTO mail_awaited (account_id, peer_id, library, until)
         VALUES (?1, ?2, ?3, ?4)",
        params![account, peer, library.as_bytes(), until],
    )? > 0;
    if !new {
        conn.execute(
            "UPDATE mail_awaited SET until = ?4
             WHERE account_id = ?1 AND peer_id = ?2 AND library = ?3",
            params![account, peer, library.as_bytes(), until],
        )?;
    }
    Ok(new)
}

/// `account` awaits no letters of the library `library` of the hub `peer`: its first one
/// there was refused.
pub fn await_no_letters(
    conn: &Connection,
    account: i64,
    peer: i64,
    library: &AccountId,
) -> Result<(), HubError> {
    conn.execute(
        "DELETE FROM mail_awaited WHERE account_id = ?1 AND peer_id = ?2 AND library = ?3",
        params![account, peer, library.as_bytes()],
    )?;
    Ok(())
}

/// Whether the person `id` of the hub `hub` is a new correspondent of `account`: not
/// among those it allows. Refused when they are and `[mail] max_allowed` has no room for one.
pub fn new_elsewhere(
    conn: &Connection,
    account: i64,
    (hub, id): (&str, &AccountId),
    config: &HubConfig,
) -> Result<bool, HubError> {
    let known = match mailbox::party(conn, id, Some(hub)) {
        Ok(other) => allows(conn, account, other)?,
        Err(HubError::NotFound) => false,
        Err(e) => return Err(e),
    };
    if !known {
        room_to_allow(conn, account, config)?;
    }
    Ok(!known)
}

/// `account` wrote to the person `to` of another hub: their answer may come (S10).
/// Whether they are a new correspondent.
pub fn wrote_elsewhere(
    conn: &Connection,
    account: i64,
    to: &mailbox::Stamp,
    now: i64,
) -> Result<bool, HubError> {
    let other = mailbox::note_remote(conn, to, now)?;
    add_allowed(conn, account, other, now)
}

/// The person `id` of the hub `hub` as a party here, if they are known here: something
/// refers to them, or they wrote a letter that `account` holds.
pub fn known_elsewhere(
    conn: &Connection,
    account: i64,
    hub: &str,
    id: &AccountId,
    now: i64,
) -> Result<Option<Party>, HubError> {
    match mailbox::party(conn, id, Some(hub)) {
        Ok(other) => return Ok(Some(other)),
        Err(HubError::NotFound) => {}
        Err(e) => return Err(e),
    }
    let stamped: Option<(i64, [u8; 16], String)> = conn
        .query_row(
            "SELECT p.id, s.sender_library, s.sender_address FROM mail_stamps s
             JOIN peers p ON p.name = s.sender_hub
             WHERE s.account_id = ?1 AND s.sender_hub = ?2 AND s.sender = ?3
               AND s.sender_kind = 'person'
             ORDER BY s.created_at DESC LIMIT 1",
            params![account, hub, id.as_bytes()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((peer, library, address)) = stamped else {
        return Ok(None);
    };
    let stamp = mailbox::Stamp {
        peer,
        account: *id,
        library: AccountId::new(library),
        address,
        mail: None,
    };
    Ok(Some(mailbox::note_remote(conn, &stamp, now)?))
}

/// Writes the letter `letter_id` (record id `id`) from `sender` into `recipient`'s
/// account with the hub's stamp, once its sealing names the recipient's current key
/// generation and the recipient's library has room for mail.
#[allow(clippy::too_many_arguments)]
fn store_letter(
    tx: &Transaction<'_>,
    sender: &Sender,
    recipient: &Person,
    id: &str,
    letter_id: &str,
    generation: u32,
    data: Vec<u8>,
    config: &HubConfig,
    now: i64,
) -> Result<(), HubError> {
    let held = key_of(tx, recipient.account)?.ok_or(HubError::NoMailKey)?;
    let sealed_to = shelfgauge_core::crypto::sealed_key_id(&data)
        .map_err(|_| HubError::BadRequest("not a sealed letter"))?;
    if generation != held.generation || sealed_to != held.generation {
        return Err(HubError::StaleMailKey);
    }
    if !room_for_mail(tx, recipient.library, data.len(), config, now)? {
        return Err(HubError::Quota("mail"));
    }
    let change = RecordChange {
        kind: MAIL_KIND.into(),
        id: id.to_owned(),
        data: Some(data),
        base: None,
    };
    store::push_records_in(
        tx,
        recipient.library,
        recipient.account,
        &[change],
        &QuotaRules::of(config),
        config.max_total_bytes(),
        now,
    )?;
    struct From<'a> {
        hub: Option<&'a str>,
        kind: &'static str,
        id: AccountId,
        library: AccountId,
        address: &'a str,
        key: MailKey,
    }
    let from = match sender {
        Sender::Person(p) => From {
            hub: None,
            kind: "person",
            id: p.public_id,
            library: p.library_public,
            address: &p.address,
            key: key_of(tx, p.account)?.ok_or(HubError::NoMailKey)?,
        },
        Sender::Library {
            public_id,
            handle,
            generation,
            public,
            ..
        } => From {
            hub: None,
            kind: "library",
            id: *public_id,
            library: *public_id,
            address: handle,
            key: MailKey {
                generation: *generation,
                public: *public,
            },
        },
        Sender::Elsewhere {
            hub,
            library,
            stamp,
        } => From {
            hub: Some(hub),
            kind: if *library { "library" } else { "person" },
            id: stamp.account,
            library: stamp.library,
            address: &stamp.address,
            key: stamp.mail.ok_or(HubError::NoMailKey)?,
        },
    };
    tx.execute(
        "INSERT INTO mail_stamps (account_id, record_id, letter_id, sender_kind, sender,
                                  sender_library, sender_address, sender_generation,
                                  created_at, sender_public, sender_hub)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (account_id, record_id) DO UPDATE SET
           letter_id = excluded.letter_id, sender_kind = excluded.sender_kind,
           sender = excluded.sender, sender_library = excluded.sender_library,
           sender_address = excluded.sender_address,
           sender_generation = excluded.sender_generation, created_at = excluded.created_at,
           sender_public = excluded.sender_public, sender_hub = excluded.sender_hub",
        params![
            recipient.account,
            id,
            letter_id,
            from.kind,
            from.id.as_bytes(),
            from.library.as_bytes(),
            from.address,
            from.key.generation,
            now,
            from.key.public.as_slice(),
            from.hub,
        ],
    )?;
    Ok(())
}

/// Delivers the group letter `letter_id` from the person `sender` to `recipient` by
/// the pass whose text has the SHA-256 `pass_hash` (V3 Phase 53.1): accepted only if
/// `recipient` registered that pass, whatever their S10 mode and in one library too;
/// a block by the recipient and the sender library's probation (toward another
/// library) refuse it, a missing pass and a block alike as [`HubError::NotAllowed`].
/// No correspondent is added: a pass opens nobody to ordinary letters. `letter` says
/// whether the day's budget has room for the request; a resend still there writes
/// nothing and is answered without it.
#[allow(clippy::too_many_arguments)]
pub fn deliver_by_pass(
    conn: &mut Connection,
    sender: &Person,
    recipient: &Person,
    pass_hash: &[u8; 32],
    letter_id: &str,
    generation: u32,
    data: Vec<u8>,
    letter: bool,
    config: &HubConfig,
    now: i64,
) -> Result<Delivered, HubError> {
    let tx = conn.transaction()?;
    let key = store::hub_key(&tx)?;
    let id = record_id(&key, &sender.public_id, letter_id);
    if let Some(stamp) = stamp(&tx, recipient.account, &id)? {
        return Ok(Delivered {
            account: recipient.account,
            at: stamp.at,
            new: false,
            new_correspondent: false,
        });
    }
    if !letter {
        return Err(HubError::MailLimit(std::time::Duration::ZERO));
    }
    if sender.account == recipient.account {
        return Err(HubError::BadRequest("a letter to oneself"));
    }
    if sender.library != recipient.library {
        let standing =
            store::standing(&tx, sender.library, &config.libraries)?.ok_or(HubError::NotFound)?;
        if standing.in_probation(now) {
            return Err(HubError::Probation);
        }
    }
    if blocked_by(&tx, recipient.account, Party::Here(sender.account))?
        || !holds_pass(&tx, recipient.account, pass_hash)?
    {
        return Err(HubError::NotAllowed);
    }
    let from = Sender::Person(sender.clone());
    store_letter(
        &tx, &from, recipient, &id, letter_id, generation, data, config, now,
    )?;
    tx.commit()?;
    Ok(Delivered {
        account: recipient.account,
        at: now,
        new: true,
        new_correspondent: false,
    })
}

fn holds_pass(tx: &Connection, account: i64, hash: &[u8; 32]) -> Result<bool, HubError> {
    Ok(tx
        .prepare_cached("SELECT 1 FROM mail_passes WHERE account_id = ?1 AND hash = ?2")?
        .query_row(params![account, hash.as_slice()], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Registers the pass with the SHA-256 `hash` for `account` (**Join**), at most `max`
/// passes an account (0 = no limit; `[mail] groups_per_account`); `true` if it was
/// new. Registering one held already changes nothing, also at the limit.
pub fn add_pass(
    conn: &Connection,
    account: i64,
    hash: &[u8; 32],
    max: u32,
    now: i64,
) -> Result<bool, HubError> {
    if holds_pass(conn, account, hash)? {
        return Ok(false);
    }
    if max > 0 {
        let held = count_of(
            conn,
            "SELECT count(*) FROM mail_passes WHERE account_id = ?1",
            account,
        )?;
        if held >= u64::from(max) {
            return Err(HubError::Quota("groups"));
        }
    }
    conn.execute(
        "INSERT INTO mail_passes (account_id, hash, created_at) VALUES (?1, ?2, ?3)",
        params![account, hash.as_slice(), now],
    )?;
    Ok(true)
}

/// Revokes `account`'s pass with the SHA-256 `hash` (**Leave**); `true` if it held one.
pub fn revoke_pass(conn: &Connection, account: i64, hash: &[u8; 32]) -> Result<bool, HubError> {
    Ok(conn.execute(
        "DELETE FROM mail_passes WHERE account_id = ?1 AND hash = ?2",
        params![account, hash.as_slice()],
    )? > 0)
}

/// How many passes `account` holds.
pub fn passes_of(conn: &Connection, account: i64) -> Result<u64, HubError> {
    count_of(
        conn,
        "SELECT count(*) FROM mail_passes WHERE account_id = ?1",
        account,
    )
}

/// Records that `sender` wrote the mailbox letter `record_id` to `library` at `now`:
/// the library may reply to it, and to the sender's earlier ones, for `days` more.
pub fn allow_reply(
    tx: &Transaction<'_>,
    library: i64,
    sender: Party,
    record_id: &str,
    days: u32,
    now: i64,
) -> Result<(), HubError> {
    let until = now + i64::from(days) * DAY;
    let table = allowance_table(sender);
    tx.execute(
        &format!("UPDATE {table} SET until = ?3 WHERE library_id = ?1 AND sender_account = ?2"),
        params![library, sender.id(), until],
    )?;
    tx.execute(
        &format!(
            "INSERT INTO {table} (library_id, sender_account, record_id, until)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (library_id, sender_account, record_id)
               DO UPDATE SET until = excluded.until"
        ),
        params![library, sender.id(), record_id, until],
    )?;
    Ok(())
}

/// Whether `library` may reply to its mailbox letter `record_id` from `sender` at `now`.
pub fn may_reply(
    conn: &Connection,
    library: i64,
    sender: Party,
    record_id: &str,
    now: i64,
) -> Result<bool, HubError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT 1 FROM {}
                 WHERE library_id = ?1 AND sender_account = ?2 AND record_id = ?3 AND until > ?4",
                allowance_table(sender)
            ),
            params![library, sender.id(), record_id, now],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether `library`'s software said it reads letters (see the hub's schema V13:
/// `letters=1` on `GET /api/library/pending` or `PUT /api/library/card`).
pub fn reads_letters(conn: &Connection, library: i64) -> Result<bool, HubError> {
    Ok(conn
        .query_row(
            "SELECT reads_letters FROM libraries WHERE id = ?1",
            [library],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Notes that `library`'s software reads letters (written once).
pub fn mark_reads_letters(conn: &Connection, library: i64) -> Result<(), HubError> {
    if !reads_letters(conn, library)? {
        conn.execute(
            "UPDATE libraries SET reads_letters = 1 WHERE id = ?1",
            [library],
        )?;
    }
    Ok(())
}

/// Whether `library` may reply to any letter of `sender` at `now`.
pub fn may_reply_any(
    conn: &Connection,
    library: i64,
    sender: Party,
    now: i64,
) -> Result<bool, HubError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT 1 FROM {}
                 WHERE library_id = ?1 AND sender_account = ?2 AND until > ?3 LIMIT 1",
                allowance_table(sender)
            ),
            params![library, sender.id(), now],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether `library` may send an automatic letter to `account` at `now` (V3 Phase 55,
/// decision 1): the account wrote to it ([`may_reply_any`]), or the library holds a live
/// reply token of it (its request waits for an answer, or it was granted access; gone
/// when the person withdraws or leaves, and when the library declines or ends it).
pub fn may_write_auto(
    conn: &Connection,
    library: i64,
    account: Party,
    now: i64,
) -> Result<bool, HubError> {
    if may_reply_any(conn, library, account, now)? {
        return Ok(true);
    }
    Ok(conn
        .query_row(
            &format!(
                "SELECT 1 FROM reply_tokens
                 WHERE library_id = ?1 AND {} = ?2 AND expires_at > ?3 LIMIT 1",
                account.token()
            ),
            params![library, account.id(), now],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Deletes the reply allowances expired at `now`, on both sides; how many.
pub fn sweep(conn: &Connection, now: i64) -> Result<usize, HubError> {
    let mut deleted = 0;
    for table in [
        "mail_allowances",
        "mail_allowances_elsewhere",
        "mail_awaited",
    ] {
        deleted += conn.execute(&format!("DELETE FROM {table} WHERE until <= ?1"), [now])?;
    }
    Ok(deleted)
}

/// An account that another one allows or blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Its hub, when it is another one.
    pub hub: Option<String>,
    /// Its public id there.
    pub account: AccountId,
    /// Its address now (of another hub: when it was last heard of).
    pub address: String,
}

/// `account`'s mail settings: who may write, and the accounts allowed and blocked (as
/// their current addresses; accounts gone are left out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// [`FROM_LIBRARY`] or [`FROM_CONTACTS`].
    pub mail_from: String,
    /// The accounts allowed.
    pub allowed: Vec<Listed>,
    /// The accounts blocked.
    pub blocked: Vec<Listed>,
    /// The passes of group conversations held (V3 Phase 53.1).
    pub passes: u64,
}

/// The parties that `rows` (a query of `here`, `elsewhere` and `at` for `account`) names,
/// oldest first.
fn listed(conn: &Connection, rows: &str, account: i64) -> Result<Vec<Listed>, HubError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT p.name, coalesce(a.public_id, r.account),
                coalesce(a.name || '.' || l.handle, r.address)
         FROM ({rows}) m
         LEFT JOIN accounts a ON a.id = m.here
         LEFT JOIN libraries l ON l.id = a.library_id
         LEFT JOIN remote_accounts r ON r.id = m.elsewhere
         LEFT JOIN peers p ON p.id = r.peer_id
         ORDER BY m.at, m.here, m.elsewhere"
    ))?;
    let rows = stmt.query_map([account], |r| {
        Ok(Listed {
            hub: r.get(0)?,
            account: AccountId::new(r.get(1)?),
            address: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// `account`'s [`Settings`].
pub fn settings(conn: &Connection, account: i64) -> Result<Settings, HubError> {
    let mail_from: String = conn.query_row(
        "SELECT mail_from FROM accounts WHERE id = ?1",
        [account],
        |r| r.get(0),
    )?;
    let allowed = listed(
        conn,
        "SELECT allowed_account AS here, NULL AS elsewhere, created_at AS at
         FROM mail_allow WHERE account_id = ?1
         UNION ALL
         SELECT NULL, allowed_account, created_at
         FROM mail_allow_elsewhere WHERE account_id = ?1",
        account,
    )?;
    let blocked = listed(
        conn,
        "SELECT blocked_account AS here, blocked_remote AS elsewhere, created_at AS at
         FROM blocks WHERE blocker_account = ?1",
        account,
    )?;
    Ok(Settings {
        mail_from,
        allowed,
        blocked,
        passes: passes_of(conn, account)?,
    })
}

/// Sets who may write to `account` ([`FROM_LIBRARY`] or [`FROM_CONTACTS`]).
pub fn set_mail_from(conn: &Connection, account: i64, mail_from: &str) -> Result<(), HubError> {
    if ![FROM_LIBRARY, FROM_CONTACTS].contains(&mail_from) {
        return Err(HubError::BadRequest("mail_from is library or contacts"));
    }
    conn.execute(
        "UPDATE accounts SET mail_from = ?2 WHERE id = ?1",
        params![account, mail_from],
    )?;
    Ok(())
}

/// Allows `other` to write to `account` (and lifts a block of it); at most
/// `[mail] max_allowed`.
pub fn allow(
    conn: &mut Connection,
    account: i64,
    other: Party,
    config: &HubConfig,
    now: i64,
) -> Result<(), HubError> {
    if other == Party::Here(account) {
        return Err(HubError::BadRequest("oneself"));
    }
    let tx = conn.transaction()?;
    if !allows(&tx, account, other)? {
        room_to_allow(&tx, account, config)?;
    }
    add_allowed(&tx, account, other, now)?;
    unblock(&tx, account, other)?;
    tx.commit()?;
    Ok(())
}

/// Takes `other` off `account`'s allowed accounts; whether it was on.
pub fn disallow(conn: &Connection, account: i64, other: Party) -> Result<bool, HubError> {
    Ok(conn.execute(
        &format!(
            "DELETE FROM {} WHERE account_id = ?1 AND allowed_account = ?2",
            allow_table(other)
        ),
        params![account, other.id()],
    )? > 0)
}

/// Blocks `other` for `account` (taking it off the allowed accounts); at most
/// `[mail] max_blocks`.
pub fn block(
    conn: &mut Connection,
    account: i64,
    other: Party,
    config: &HubConfig,
    now: i64,
) -> Result<(), HubError> {
    if other == Party::Here(account) {
        return Err(HubError::BadRequest("oneself"));
    }
    let tx = conn.transaction()?;
    if !blocked_by(&tx, account, other)? {
        let max = u64::from(config.mail.max_blocks);
        let held = count_of(
            &tx,
            "SELECT count(*) FROM blocks WHERE blocker_account = ?1",
            account,
        )?;
        if max > 0 && held >= max {
            return Err(HubError::Quota("accounts blocked"));
        }
        tx.execute(
            &format!(
                "INSERT INTO blocks (blocker_account, {}, created_at) VALUES (?1, ?2, ?3)",
                other.blocked()
            ),
            params![account, other.id(), now],
        )?;
    }
    disallow(&tx, account, other)?;
    tx.commit()?;
    Ok(())
}

/// Lifts `account`'s block of `other`; whether there was one.
pub fn unblock(conn: &Connection, account: i64, other: Party) -> Result<bool, HubError> {
    Ok(conn.execute(
        &format!(
            "DELETE FROM blocks WHERE blocker_account = ?1 AND {} = ?2",
            other.blocked()
        ),
        params![account, other.id()],
    )? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_ids_differ_by_sender_and_letter() {
        let (a, b) = (AccountId::new([1; 16]), AccountId::new([2; 16]));
        let key = [9; 32];
        assert_eq!(record_id(&key, &a, "l1"), record_id(&key, &a, "l1"));
        assert_ne!(record_id(&key, &a, "l1"), record_id(&key, &b, "l1"));
        assert_ne!(record_id(&key, &a, "l1"), record_id(&key, &a, "l2"));
        assert_ne!(record_id(&key, &a, "l1"), record_id(&[8; 32], &a, "l1"));
    }

    #[test]
    fn a_mail_key_goes_only_forward() {
        let conn = store::open_in_memory();
        conn.execute_batch(
            "INSERT INTO libraries (id, public_id, handle, token_hash, created_at, last_seen_at)
               VALUES (1, x'01', 'smiths', x'02', 0, 0);
             INSERT INTO accounts (id, library_id, public_id, name, role, created_at, last_seen_at)
               VALUES (1, 1, x'03', 'olga', 'owner', 0, 0);",
        )
        .unwrap();
        let key = |generation, b| MailKey {
            generation,
            public: [b; 32],
        };
        put_key(&conn, 1, &key(2, 1), 0).unwrap();
        put_key(&conn, 1, &key(2, 1), 1).unwrap();
        assert!(matches!(
            put_key(&conn, 1, &key(2, 2), 2),
            Err(HubError::KeyChange(_))
        ));
        assert!(matches!(
            put_key(&conn, 1, &key(1, 3), 3),
            Err(HubError::KeyChange(_))
        ));
        put_key(&conn, 1, &key(3, 4), 4).unwrap();
        assert_eq!(key_of(&conn, 1).unwrap(), Some(key(3, 4)));
        assert!(put_key(&conn, 1, &key(0, 4), 4).is_err());
    }

    #[test]
    fn passes_go_with_the_account_and_a_new_mail_key() {
        let conn = store::open_in_memory();
        conn.execute_batch(
            "INSERT INTO libraries (id, public_id, handle, token_hash, created_at, last_seen_at)
               VALUES (1, x'01010101010101010101010101010101', 'smiths', x'02', 0, 0);
             INSERT INTO accounts (id, library_id, public_id, name, role, created_at, last_seen_at)
               VALUES (1, 1, x'03030303030303030303030303030303', 'olga', 'owner', 0, 0),
                      (2, 1, x'04040404040404040404040404040404', 'ivan', 'reader', 0, 0);",
        )
        .unwrap();
        let key = |generation, b| MailKey {
            generation,
            public: [b; 32],
        };
        // The first key and the same one again keep the passes; a new generation not.
        assert!(add_pass(&conn, 1, &[1; 32], 0, 0).unwrap());
        put_key(&conn, 1, &key(1, 1), 0).unwrap();
        put_key(&conn, 1, &key(1, 1), 0).unwrap();
        assert_eq!(passes_of(&conn, 1).unwrap(), 1);
        put_key(&conn, 1, &key(2, 2), 0).unwrap();
        assert_eq!(passes_of(&conn, 1).unwrap(), 0);
        // A deleted account takes its passes along; another's stay.
        add_pass(&conn, 2, &[1; 32], 0, 0).unwrap();
        add_pass(&conn, 2, &[2; 32], 0, 0).unwrap();
        add_pass(&conn, 1, &[3; 32], 0, 0).unwrap();
        store::delete_account(&conn, 2, 2000).unwrap();
        let left: i64 = conn
            .query_row("SELECT count(*) FROM mail_passes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1);
        assert!(revoke_pass(&conn, 1, &[3; 32]).unwrap());
        assert!(!revoke_pass(&conn, 1, &[3; 32]).unwrap());
    }
}
