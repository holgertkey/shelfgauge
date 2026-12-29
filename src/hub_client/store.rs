//! The hub tables of `userdata.sqlite` (schema version 6, see
//! [`crate::annotations::store`]): the library on its hub with its key generations,
//! each profile's account in it, the removal queue, every profile's shelf and outbox,
//! and the accounts of 0.18–0.20 until their last pull.
//!
//! Functions take a [`Connection`] of the user-data database and never open a
//! transaction of their own unless they say so.

use std::fmt;

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::HubUrl;
use super::keys::{AccountKey, PersonalKey};
use crate::hub::{AccountId, Secret};
use crate::profiles::ProfileId;
use crate::publication::BookKey;
use crate::publication::format::PublicationId;
use crate::storage::StorageError;

/// The library on its hub as this instance holds it. `Debug` hides the token.
#[derive(Clone)]
pub struct HubLibrary {
    /// The hub.
    pub hub_url: HubUrl,
    /// The library's public id (in every manifest header it publishes).
    pub library_id: AccountId,
    /// The handle: the `library` part of every member's address.
    pub handle: String,
    /// The library's token.
    pub token: Secret,
    /// When it was created on the hub (Unix seconds).
    pub created_at: i64,
    /// When the hub deletes it unless it is used (V3 Phase 44; `None` once used).
    pub unused_delete_at: Option<i64>,
}

impl fmt::Debug for HubLibrary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubLibrary")
            .field("hub_url", &self.hub_url)
            .finish_non_exhaustive()
    }
}

/// A stored value is not what this build writes.
fn corrupt(what: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(0, what.to_owned(), rusqlite::types::Type::Blob)
}

fn public_id(bytes: Vec<u8>, what: &str) -> rusqlite::Result<AccountId> {
    Ok(AccountId::new(bytes.try_into().map_err(|_| corrupt(what))?))
}

fn key(bytes: Vec<u8>, what: &str) -> rusqlite::Result<AccountKey> {
    Ok(AccountKey::new(
        bytes.try_into().map_err(|_| corrupt(what))?,
    ))
}

/// The library on its hub, if it was created there.
pub fn library(conn: &Connection) -> Result<Option<HubLibrary>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT hub_url, library_id, handle, token, created_at, unused_delete_at
             FROM hub_library",
            [],
            |row| {
                let url: String = row.get(0)?;
                Ok(HubLibrary {
                    hub_url: HubUrl::parse(&url).map_err(|_| corrupt("hub_url"))?,
                    library_id: public_id(row.get(1)?, "library_id")?,
                    handle: row.get(2)?,
                    token: Secret::from_text(&row.get::<_, String>(3)?),
                    created_at: row.get(4)?,
                    unused_delete_at: row.get(5)?,
                })
            },
        )
        .optional()?)
}

/// The first account of a library just put on its hub, when the admin who registers
/// chose this computer as their device (V3 Phase 53.4). `Debug` hides the keys.
#[derive(Clone)]
pub struct FirstAccount {
    /// The admin's profile.
    pub profile: ProfileId,
    /// The name part of their address.
    pub name: String,
    /// The account key.
    pub key: AccountKey,
    /// Their personal key, made with the account.
    pub personal: PersonalKey,
    /// The computer as a device of the account.
    pub device: super::SignedIn,
}

impl FirstAccount {
    /// A first account with fixed keys and a fixed device, for tests.
    #[doc(hidden)]
    pub fn test(profile: ProfileId, account: AccountId, key: AccountKey, name: &str) -> Self {
        Self {
            profile,
            name: name.to_owned(),
            key,
            personal: PersonalKey {
                key_id: 1,
                key: AccountKey::new([0x42; 32]),
            },
            device: super::SignedIn {
                account,
                device: 1,
                token: Secret::from_text("device-token"),
            },
        }
    }
}

impl fmt::Debug for FirstAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FirstAccount")
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

/// Stores the library created on `hub_url` with its first key generation and, if the
/// admin who registered chose this computer as their device, their account with the
/// computer's device token and their personal key, in one transaction. The account
/// gets the library key as a record at its first sync, as any account.
#[allow(clippy::too_many_arguments)]
pub fn save_library(
    conn: &Connection,
    hub_url: &HubUrl,
    library_id: AccountId,
    handle: &str,
    token: &Secret,
    library_key: &AccountKey,
    first: Option<&FirstAccount>,
    now: i64,
) -> Result<(), StorageError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM hub_removed_unused", [])?;
    tx.execute(
        "INSERT INTO hub_library (id, hub_url, library_id, handle, token, created_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5)",
        params![
            hub_url.to_string(),
            library_id.as_bytes().as_slice(),
            handle,
            token.as_str(),
            now
        ],
    )?;
    tx.execute(
        "INSERT INTO hub_library_keys (key_id, key, created_at) VALUES (1, ?1, ?2)",
        params![library_key.as_bytes().as_slice(), now],
    )?;
    if let Some(first) = first {
        tx.execute(
            "INSERT INTO hub_accounts (profile_id, account_id, account_key, name, created_at,
                 on_this_computer, device_id, device_token, personal_key, personal_key_id)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, ?9)",
            params![
                first.profile.0,
                first.device.account.as_bytes().as_slice(),
                first.key.as_bytes().as_slice(),
                first.name,
                now,
                first.device.device,
                first.device.token.as_str(),
                first.personal.key.as_bytes().as_slice(),
                first.personal.key_id,
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The personal key of `profile` this computer holds: only while the person chose it
/// as their device ([`HubAccount::on_this_computer`]); `fresh` is stored as its first
/// generation if it has none yet (the caller makes one each time; it is dropped when a
/// key exists).
pub fn personal_key_here(
    conn: &Connection,
    profile: ProfileId,
    fresh: &PersonalKey,
) -> Result<Option<PersonalKey>, StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET personal_key = ?2, personal_key_id = ?3
          WHERE profile_id = ?1 AND on_this_computer = 1 AND personal_key IS NULL",
        params![profile.0, fresh.key.as_bytes().as_slice(), fresh.key_id],
    )?;
    Ok(account(conn, profile)?
        .filter(|a| a.on_this_computer)
        .and_then(|a| a.personal))
}

/// Makes this computer a device of `profile`'s account (**Sign in to the hub on this
/// computer**, V3 Phase 53.4): its device token and the person's newest personal key;
/// queues their marks of the books on their shelf, as the outbox triggers would have.
/// The next pull starts over: their personal records were pulled so far without being
/// opened, and the cursor says which versions of them were seen (the base of a push).
pub fn set_here(
    conn: &Connection,
    profile: ProfileId,
    device: &super::SignedIn,
    personal: Option<&PersonalKey>,
) -> Result<(), StorageError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE hub_accounts SET on_this_computer = 1, device_id = ?2, device_token = ?3,
             personal_key = ?4, personal_key_id = ?5, last_seq = 0
         WHERE profile_id = ?1",
        params![
            profile.0,
            device.device,
            device.token.as_str(),
            personal.map(|p| p.key.as_bytes().to_vec()),
            personal.map(|p| p.key_id),
        ],
    )?;
    queue_marks(&tx, profile)?;
    tx.commit()?;
    Ok(())
}

/// Queues the annotations and positions of `profile` on its hub shelf for the outbox.
fn queue_marks(conn: &Connection, profile: ProfileId) -> Result<(), StorageError> {
    conn.execute(
        "INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key)
         SELECT n.profile_id, 'annotation', n.id FROM annotations n
          WHERE n.profile_id = ?1 AND n.deleted_reason IS NOT 'book_removed'
            AND EXISTS (SELECT 1 FROM hub_shelf s WHERE s.profile_id = n.profile_id
                          AND s.book_key = n.book_key AND s.state <> 'removing')",
        [profile.0],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key)
         SELECT r.profile_id, 'position', r.book_key FROM reading_positions r
          WHERE r.profile_id = ?1 AND r.deleted_at IS NULL
            AND EXISTS (SELECT 1 FROM hub_shelf s WHERE s.profile_id = r.profile_id
                          AND s.book_key = r.book_key AND s.state <> 'removing')",
        [profile.0],
    )?;
    Ok(())
}

/// Stores the device token this computer got for an account it already holds the
/// personal key of (a library of 0.27 upgraded: the former owner's), V3 Phase 53.4.
pub fn set_device_here(
    conn: &Connection,
    profile: ProfileId,
    device: &super::SignedIn,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET device_id = ?2, device_token = ?3 WHERE profile_id = ?1",
        params![profile.0, device.device, device.token.as_str()],
    )?;
    Ok(())
}

/// Notes that the hub no longer knows `profile`'s account as the library's owner.
pub fn owner_released(conn: &Connection, profile: ProfileId) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET hub_owner = 0 WHERE profile_id = ?1",
        [profile.0],
    )?;
    Ok(())
}

/// Ends "this computer is my device" for `profile`: deletes the personal key and the
/// device token here, and the queued personal records (their notes made here stay
/// here). The account itself, its key and its shelf stay.
pub fn clear_here(conn: &Connection, profile: ProfileId) -> Result<(), StorageError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE hub_accounts SET on_this_computer = 0, device_id = NULL, device_token = NULL,
             personal_key = NULL, personal_key_id = NULL
         WHERE profile_id = ?1",
        [profile.0],
    )?;
    tx.execute(
        "DELETE FROM hub_outbox WHERE profile_id = ?1 AND kind IN ('annotation', 'position')",
        [profile.0],
    )?;
    tx.commit()?;
    Ok(())
}

/// Stores a changed handle.
pub fn set_handle(conn: &Connection, handle: &str) -> Result<(), StorageError> {
    conn.execute("UPDATE hub_library SET handle = ?1", [handle])?;
    Ok(())
}

/// Forgets the library on its hub with its keys, every account, shelf and outbox, the
/// removal queue and the contact window's history (local annotations and positions
/// stay).
pub fn forget_library(conn: &Connection) -> Result<(), StorageError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "DELETE FROM hub_requests; DELETE FROM hub_accounts; DELETE FROM hub_removals;
         DELETE FROM hub_library_keys; DELETE FROM hub_catalog; DELETE FROM hub_catalog_chunks;
         DELETE FROM hub_catalog_covers; DELETE FROM hub_presence; DELETE FROM hub_library;
         DELETE FROM hub_library_keypairs; UPDATE hub_card SET published_hash = NULL;
         DELETE FROM hub_mailbox; DELETE FROM hub_grants; DELETE FROM hub_blocks;
         DELETE FROM hub_answered; DELETE FROM hub_audience_keys;
         DELETE FROM hub_audience_catalog; DELETE FROM hub_audience_chunks;
         DELETE FROM hub_audience_covers; DELETE FROM hub_lent; DELETE FROM hub_shared;
         DELETE FROM hub_letters; DELETE FROM hub_auto; DELETE FROM hub_vault;
         DELETE FROM hub_removed; DELETE FROM hub_trusted; DELETE FROM hub_waits;",
    )?;
    super::backup::forget_all(&tx)?;
    tx.commit()?;
    Ok(())
}

/// Stores when the hub deletes the library unless it is used (`None`: it was used).
pub fn set_unused_delete_at(conn: &Connection, at: Option<i64>) -> Result<(), StorageError> {
    conn.execute("UPDATE hub_library SET unused_delete_at = ?1", [at])?;
    Ok(())
}

/// Clears the library's hub data ([`forget_library`]) after its hub deleted it as
/// unused at `now`, remembering it for the page (with the days it had, rounded: the
/// hub's clock and this computer's differ by seconds).
pub fn forget_unused_library(conn: &Connection, now: i64) -> Result<(), StorageError> {
    let days: Option<i64> = conn
        .query_row(
            "SELECT (unused_delete_at - created_at + 43200) / 86400 FROM hub_library",
            [],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    forget_library(conn)?;
    conn.execute(
        "INSERT OR REPLACE INTO hub_removed_unused (id, removed_at, days) VALUES (1, ?1, ?2)",
        params![now, days.unwrap_or(0).max(0)],
    )?;
    Ok(())
}

/// When the hub deleted the library as unused, and after how many days, if it did
/// and it was not put on a hub again.
pub fn removed_unused(conn: &Connection) -> Result<Option<(i64, i64)>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT removed_at, days FROM hub_removed_unused",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// Every generation of the library key, oldest first.
pub fn library_keys(conn: &Connection) -> Result<Vec<(u32, AccountKey)>, StorageError> {
    let mut stmt = conn.prepare("SELECT key_id, key FROM hub_library_keys ORDER BY key_id")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, key(row.get(1)?, "key")?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The current (newest) generation of the library key.
pub fn current_library_key(conn: &Connection) -> Result<Option<(u32, AccountKey)>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT key_id, key FROM hub_library_keys ORDER BY key_id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, key(row.get(1)?, "key")?)),
        )
        .optional()?)
}

/// Stores `key` as the next generation of the library key; returns its id.
pub fn add_library_key(conn: &Connection, key: &AccountKey, now: i64) -> Result<u32, StorageError> {
    Ok(conn.query_row(
        "INSERT INTO hub_library_keys (key_id, key, created_at)
         VALUES ((SELECT coalesce(max(key_id), 0) + 1 FROM hub_library_keys), ?1, ?2)
         RETURNING key_id",
        params![key.as_bytes().as_slice(), now],
        |row| row.get(0),
    )?)
}

/// What a pending invite is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteKind {
    /// A new account for the profile.
    New,
    /// A new password for the profile's existing account.
    Reset,
}

impl InviteKind {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Reset => "reset",
        }
    }
}

/// An invite the hub holds for a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInvite {
    /// The invite's public id (kept by the account it creates).
    pub id: AccountId,
    /// What it is for.
    pub kind: InviteKind,
    /// When it expires (Unix seconds).
    pub expires_at: i64,
}

/// A profile's account in the library as this instance holds it. `Debug` hides the
/// key.
#[derive(Clone)]
pub struct HubAccount {
    /// The profile.
    pub profile: ProfileId,
    /// Whether the person chose this computer as one of their devices (V3 Phase 53.4):
    /// then it holds their personal key, and their reading here goes to the hub.
    pub on_this_computer: bool,
    /// The computer as a device of the account: its id and token on the hub.
    pub device: Option<(i64, Secret)>,
    /// Whether the hub still knows the account as its library's owner (0.27).
    pub hub_owner: bool,
    /// The account's public id; `None` until a new person's invite is redeemed.
    pub account: Option<AccountId>,
    /// The account key.
    pub key: AccountKey,
    /// The personal key: only with [`on_this_computer`](Self::on_this_computer) (see
    /// [`personal_key_here`]).
    pub personal: Option<PersonalKey>,
    /// The name part of the address, once known.
    pub name: Option<String>,
    /// The pending invite, if any.
    pub invite: Option<PendingInvite>,
    /// The newest library key generation pushed into the account.
    pub keys_sent: u32,
    /// The library's name last sent into the account with its keys.
    pub name_sent: Option<String>,
    /// Its devices, as the hub's account list said last.
    pub devices: u32,
    /// When one of its devices last called the hub, as the list said last.
    pub last_seen_at: Option<i64>,
    /// When the account was found gone from the hub's list (left or expired).
    pub gone_at: Option<i64>,
    /// When the account expires unless a device of theirs is used, as the list said.
    pub expires_at: Option<i64>,
    /// From when the admin is shown the expiry.
    pub expiry_warning_at: Option<i64>,
    /// When the hub deletes the account the admin deleted (read only until then).
    pub delete_at: Option<i64>,
    /// Whether the profile goes here too once the hub's account is gone.
    pub delete_profile: bool,
    /// The member's recovery code, if they trusted it to the library.
    pub recovery_code: Option<String>,
    /// When this row was made (Unix seconds).
    pub created_at: i64,
    /// The last record `seq` pulled.
    pub last_seq: i64,
    /// The last successful sync (Unix seconds).
    pub synced_at: Option<i64>,
    /// The error of the last failed sync, for the profile page.
    pub sync_error: Option<String>,
}

impl fmt::Debug for HubAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubAccount")
            .field("profile", &self.profile)
            .field("on_this_computer", &self.on_this_computer)
            .finish_non_exhaustive()
    }
}

impl HubAccount {
    /// Whether the account exists on the hub as far as this instance knows: it has
    /// an id and was not found gone.
    pub fn on_hub(&self) -> bool {
        self.account.is_some() && self.gone_at.is_none()
    }
}

fn account_row(row: &Row<'_>) -> rusqlite::Result<HubAccount> {
    let invite = match (
        row.get::<_, Option<Vec<u8>>>("invite_id")?,
        row.get::<_, Option<String>>("invite_kind")?,
        row.get::<_, Option<i64>>("invite_expires_at")?,
    ) {
        (Some(id), Some(kind), Some(expires_at)) => Some(PendingInvite {
            id: public_id(id, "invite_id")?,
            kind: if kind == "reset" {
                InviteKind::Reset
            } else {
                InviteKind::New
            },
            expires_at,
        }),
        _ => None,
    };
    Ok(HubAccount {
        profile: ProfileId(row.get("profile_id")?),
        on_this_computer: row.get("on_this_computer")?,
        device: match (
            row.get::<_, Option<i64>>("device_id")?,
            row.get::<_, Option<String>>("device_token")?,
        ) {
            (Some(id), Some(token)) => Some((id, Secret::from_text(&token))),
            _ => None,
        },
        hub_owner: row.get("hub_owner")?,
        account: row
            .get::<_, Option<Vec<u8>>>("account_id")?
            .map(|id| public_id(id, "account_id"))
            .transpose()?,
        key: key(row.get("account_key")?, "account_key")?,
        personal: match (
            row.get::<_, Option<Vec<u8>>>("personal_key")?,
            row.get::<_, Option<u32>>("personal_key_id")?,
        ) {
            (Some(k), Some(key_id)) => Some(PersonalKey {
                key_id,
                key: key(k, "personal_key")?,
            }),
            _ => None,
        },
        name: row.get("name")?,
        invite,
        keys_sent: row.get("keys_sent")?,
        name_sent: row.get("name_sent")?,
        devices: row.get("devices")?,
        last_seen_at: row.get("last_seen_at")?,
        gone_at: row.get("gone_at")?,
        expires_at: row.get("expires_at")?,
        expiry_warning_at: row.get("expiry_warning_at")?,
        delete_at: row.get("delete_at")?,
        delete_profile: row.get("delete_profile")?,
        recovery_code: row.get("recovery_code")?,
        created_at: row.get("created_at")?,
        last_seq: row.get("last_seq")?,
        synced_at: row.get("synced_at")?,
        sync_error: row.get("sync_error")?,
    })
}

/// The account of `profile` in the library, if it has one (or a pending invite).
pub fn account(conn: &Connection, profile: ProfileId) -> Result<Option<HubAccount>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT * FROM hub_accounts WHERE profile_id = ?1",
            [profile.0],
            account_row,
        )
        .optional()?)
}

/// Every profile's account (with pending ones), by profile.
pub fn accounts(conn: &Connection) -> Result<Vec<HubAccount>, StorageError> {
    let mut stmt = conn.prepare("SELECT * FROM hub_accounts ORDER BY profile_id")?;
    let rows = stmt.query_map([], account_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Stores a pending invite of `profile`: for a new account (a fresh account key
/// replaces any old row of a gone account, with its shelf and outbox) or a reset of
/// its existing one (the key stays).
pub fn save_invite(
    conn: &Connection,
    profile: ProfileId,
    key: &AccountKey,
    invite: &PendingInvite,
    now: i64,
) -> Result<(), StorageError> {
    match invite.kind {
        InviteKind::New => {
            forget_backup(conn, profile)?;
            conn.execute(
                "DELETE FROM hub_accounts WHERE profile_id = ?1",
                [profile.0],
            )?;
            conn.execute(
                "INSERT INTO hub_accounts (profile_id, account_key, invite_id, invite_kind,
                     invite_expires_at, created_at)
                 VALUES (?1, ?2, ?3, 'new', ?4, ?5)",
                params![
                    profile.0,
                    key.as_bytes().as_slice(),
                    invite.id.as_bytes().as_slice(),
                    invite.expires_at,
                    now
                ],
            )?;
        }
        InviteKind::Reset => {
            conn.execute(
                "UPDATE hub_accounts SET invite_id = ?2, invite_kind = 'reset',
                     invite_expires_at = ?3
                 WHERE profile_id = ?1",
                params![
                    profile.0,
                    invite.id.as_bytes().as_slice(),
                    invite.expires_at
                ],
            )?;
        }
    }
    Ok(())
}

/// Drops the pending invite of `profile` (spent, withdrawn or expired).
pub fn clear_invite(conn: &Connection, profile: ProfileId) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET invite_id = NULL, invite_kind = NULL, invite_expires_at = NULL
         WHERE profile_id = ?1",
        [profile.0],
    )?;
    Ok(())
}

/// What the hub's account list says of one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedAccount {
    /// The public id.
    pub id: AccountId,
    /// The name part of the address.
    pub name: String,
    /// Its devices.
    pub devices: u32,
    /// When one of them last called the hub.
    pub last_seen_at: Option<i64>,
    /// The member invite that created it.
    pub invite: Option<AccountId>,
    /// When it expires unless a device of theirs is used (`None`: never).
    pub expires_at: Option<i64>,
    /// From when the admin is shown the expiry.
    pub expiry_warning_at: Option<i64>,
    /// When the hub deletes it (the admin deleted it), if pending.
    pub delete_at: Option<i64>,
}

/// Brings the accounts up to date with the hub's account list: an account whose
/// invite was redeemed gets its id and name; listed ones get their device count,
/// last call and name; an account with an id missing from the list is marked gone
/// at `now` (left or expired; its row stays for **Invite again**). Returns the
/// profiles whose accounts appeared or went.
pub fn apply_account_list(
    conn: &mut Connection,
    listed: &[ListedAccount],
    now: i64,
) -> Result<Vec<ProfileId>, StorageError> {
    let tx = conn.transaction()?;
    let mut changed = Vec::new();
    for account in listed {
        let joined = match account.invite {
            Some(invite) => tx
                .query_row(
                    "UPDATE hub_accounts SET account_id = ?2, invite_id = NULL,
                         invite_kind = NULL, invite_expires_at = NULL
                     WHERE invite_id = ?1 AND invite_kind = 'new' AND account_id IS NULL
                     RETURNING profile_id",
                    params![
                        invite.as_bytes().as_slice(),
                        account.id.as_bytes().as_slice()
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?,
            None => None,
        };
        if let Some(profile) = joined {
            changed.push(ProfileId(profile));
        }
        tx.execute(
            "UPDATE hub_accounts SET name = ?2, devices = ?3, last_seen_at = ?4, gone_at = NULL,
                 expires_at = ?5, expiry_warning_at = ?6, delete_at = ?7,
                 delete_profile = delete_profile AND ?7 IS NOT NULL
             WHERE account_id = ?1",
            params![
                account.id.as_bytes().as_slice(),
                account.name,
                account.devices,
                account.last_seen_at,
                account.expires_at,
                account.expiry_warning_at,
                account.delete_at
            ],
        )?;
    }
    let known: Vec<(i64, Vec<u8>)> = {
        let mut stmt = tx.prepare(
            "SELECT profile_id, account_id FROM hub_accounts
             WHERE account_id IS NOT NULL AND gone_at IS NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (profile, id) in known {
        if !listed.iter().any(|a| a.id.as_bytes().as_slice() == id) {
            tx.execute(
                "UPDATE hub_accounts SET gone_at = ?2, devices = 0 WHERE profile_id = ?1",
                params![profile, now],
            )?;
            changed.push(ProfileId(profile));
        }
    }
    tx.commit()?;
    Ok(changed)
}

/// Stores the newest library key generation pushed into the account of `profile`, and
/// the library's name sent with it.
pub fn set_keys_sent(
    conn: &Connection,
    profile: ProfileId,
    key_id: u32,
    name: &str,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET keys_sent = max(keys_sent, ?2), name_sent = ?3
         WHERE profile_id = ?1",
        params![profile.0, key_id, name],
    )?;
    Ok(())
}

/// Stores an account's name (the name part of its address).
pub fn set_name(conn: &Connection, profile: ProfileId, name: &str) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET name = ?2 WHERE profile_id = ?1",
        params![profile.0, name],
    )?;
    Ok(())
}

/// Forgets the account of `profile` on this instance, with its shelf and outbox
/// (local annotations and positions stay); `false` when there was none.
pub fn forget_account(conn: &Connection, profile: ProfileId) -> Result<bool, StorageError> {
    forget_backup(conn, profile)?;
    Ok(conn.execute(
        "DELETE FROM hub_accounts WHERE profile_id = ?1",
        [profile.0],
    )? == 1)
}

/// Forgets the sealed backup of `profile`'s account (it is gone, or replaced by a new
/// person's).
fn forget_backup(conn: &Connection, profile: ProfileId) -> Result<(), StorageError> {
    if let Some(id) = account(conn, profile)?.and_then(|a| a.account) {
        super::backup::forget(conn, &id)?;
    }
    Ok(())
}

/// What [`queue_removal`] deletes on the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    /// A member's account.
    Account(AccountId),
    /// A pending invite.
    Invite(AccountId),
}

/// Queues the deletion of an account or invite on the hub (the profile is gone or
/// going; the hub may be unreachable now).
pub fn queue_removal(conn: &Connection, removal: Removal) -> Result<(), StorageError> {
    let (id, kind) = match removal {
        Removal::Account(id) => (id, "account"),
        Removal::Invite(id) => (id, "invite"),
    };
    conn.execute(
        "INSERT OR IGNORE INTO hub_removals (public_id, kind) VALUES (?1, ?2)",
        params![id.as_bytes().as_slice(), kind],
    )?;
    Ok(())
}

/// The queued removals.
pub fn removals(conn: &Connection) -> Result<Vec<Removal>, StorageError> {
    let mut stmt = conn.prepare("SELECT public_id, kind FROM hub_removals")?;
    let rows = stmt.query_map([], |row| {
        let id = public_id(row.get(0)?, "public_id")?;
        Ok(if row.get::<_, String>(1)? == "invite" {
            Removal::Invite(id)
        } else {
            Removal::Account(id)
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Drops a removal that the hub carried out.
pub fn removal_done(conn: &Connection, removal: Removal) -> Result<(), StorageError> {
    let (Removal::Account(id) | Removal::Invite(id)) = removal;
    conn.execute(
        "DELETE FROM hub_removals WHERE public_id = ?1",
        [id.as_bytes().as_slice()],
    )?;
    Ok(())
}

/// Stores the admin's deletion of `profile`'s account on the hub, due at `delete_at`
/// (`None`: cancelled); with `delete_profile` the profile goes here too once the
/// hub's account is gone.
pub fn set_deletion(
    conn: &Connection,
    profile: ProfileId,
    delete_at: Option<i64>,
    delete_profile: bool,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET delete_at = ?2, delete_profile = ?3 WHERE profile_id = ?1",
        params![profile.0, delete_at, delete_profile && delete_at.is_some()],
    )?;
    Ok(())
}

/// The profiles the admin deleted whose accounts the hub deleted meanwhile: they go
/// here too.
pub fn deleted_with_hub(conn: &Connection) -> Result<Vec<ProfileId>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT profile_id FROM hub_accounts
         WHERE delete_profile AND gone_at IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |row| Ok(ProfileId(row.get(0)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Stores (or with `None` forgets) the recovery code a member trusted to the library.
pub fn set_recovery_code(
    conn: &Connection,
    profile: ProfileId,
    code: Option<&str>,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET recovery_code = ?2 WHERE profile_id = ?1",
        params![profile.0, code],
    )?;
    Ok(())
}

/// Where a book on the shelf stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShelfState {
    /// Its blobs are being uploaded (or an upload was interrupted).
    Uploading,
    /// On the hub.
    Published,
    /// Deleted by the hub after `publication_expiry_days` without opening.
    Expired,
    /// Taken off the shelf; the hub's copy and records are still to be deleted.
    Removing,
}

impl ShelfState {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uploading => "uploading",
            Self::Published => "published",
            Self::Expired => "expired",
            Self::Removing => "removing",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "uploading" => Self::Uploading,
            "published" => Self::Published,
            "expired" => Self::Expired,
            "removing" => Self::Removing,
            _ => return None,
        })
    }
}

/// How a shelf book reaches the devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShelfKind {
    /// Its publication is on the hub.
    Upload,
    /// As book files (`.sgbook`) only: the hub never had it.
    File,
}

impl ShelfKind {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::File => "file",
        }
    }
}

/// A book on a profile's shelf. `Debug` hides the publication id and book key.
#[derive(Clone)]
pub struct ShelfEntry {
    /// The book's content key.
    pub content_key: Vec<u8>,
    /// The publication, once one is made.
    pub publication: Option<PublicationId>,
    /// The publication's book key.
    pub book_key: Option<BookKey>,
    /// Whether this instance published it.
    pub own: bool,
    /// On the hub or as files.
    pub kind: ShelfKind,
    /// Where it stands.
    pub state: ShelfState,
    /// The mark of the library that put it on the shelf (its id, `shelf_mark`).
    pub instance: String,
    /// The title.
    pub title: String,
    /// The authors joined with `, `.
    pub authors: String,
    /// When it was published (Unix seconds).
    pub published_at: Option<i64>,
    /// The last change of the shelf item (Unix seconds).
    pub updated_at: i64,
}

impl fmt::Debug for ShelfEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShelfEntry")
            .field("own", &self.own)
            .field("kind", &self.kind)
            .field("state", &self.state)
            .field("updated_at", &self.updated_at)
            .finish_non_exhaustive()
    }
}

fn shelf_row(row: &Row<'_>) -> rusqlite::Result<ShelfEntry> {
    let publication: Option<Vec<u8>> = row.get("publication_id")?;
    let key: Option<Vec<u8>> = row.get("cipher_key")?;
    let state: String = row.get("state")?;
    let kind: String = row.get("kind")?;
    Ok(ShelfEntry {
        content_key: row.get("book_key")?,
        publication: publication
            .map(|p| p.try_into().map(PublicationId::new))
            .transpose()
            .map_err(|_| corrupt("publication_id"))?,
        book_key: key
            .map(|k| k.try_into().map(BookKey::new))
            .transpose()
            .map_err(|_| corrupt("cipher_key"))?,
        own: row.get("own")?,
        kind: if kind == "file" {
            ShelfKind::File
        } else {
            ShelfKind::Upload
        },
        state: ShelfState::parse(&state).ok_or_else(|| corrupt("state"))?,
        instance: row.get("instance")?,
        title: row.get("title")?,
        authors: row.get("authors")?,
        published_at: row.get("published_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// The shelf entry of the book with `content_key`, if it is on `profile`'s shelf.
pub fn shelf_entry(
    conn: &Connection,
    profile: ProfileId,
    content_key: &[u8],
) -> Result<Option<ShelfEntry>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT * FROM hub_shelf WHERE profile_id = ?1 AND book_key = ?2",
            params![profile.0, content_key],
            shelf_row,
        )
        .optional()?)
}

/// The books on `profile`'s shelf, oldest change first.
pub fn shelf(conn: &Connection, profile: ProfileId) -> Result<Vec<ShelfEntry>, StorageError> {
    let mut stmt =
        conn.prepare("SELECT * FROM hub_shelf WHERE profile_id = ?1 ORDER BY updated_at, rowid")?;
    let rows = stmt.query_map([profile.0], shelf_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Puts a book this instance is publishing on the shelf (state `uploading`), replacing
/// an earlier entry of the same book. Call [`enqueue_book`] once it is published.
pub fn begin_publish(
    conn: &Connection,
    profile: ProfileId,
    entry: &ShelfEntry,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT OR REPLACE INTO hub_shelf
             (profile_id, book_key, publication_id, cipher_key, own, kind, state, instance,
              title, authors, published_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 1, 'upload', 'uploading', ?5, ?6, ?7, ?8, ?9)",
        params![
            profile.0,
            entry.content_key,
            entry.publication.map(|p| p.as_bytes().to_vec()),
            entry.book_key.as_ref().map(|k| k.as_bytes().to_vec()),
            entry.instance,
            entry.title,
            entry.authors,
            entry.published_at,
            entry.updated_at,
        ],
    )?;
    Ok(())
}

/// Puts a book this instance exported as a book file on the shelf (kind `file`, state
/// `published`: there is nothing to upload), replacing an earlier entry of the same
/// book. Call [`enqueue_book`] after it.
pub fn put_file(
    conn: &Connection,
    profile: ProfileId,
    entry: &ShelfEntry,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT OR REPLACE INTO hub_shelf
             (profile_id, book_key, publication_id, cipher_key, own, kind, state, instance,
              title, authors, published_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 1, 'file', 'published', ?5, ?6, ?7, ?8, ?9)",
        params![
            profile.0,
            entry.content_key,
            entry.publication.map(|p| p.as_bytes().to_vec()),
            entry.book_key.as_ref().map(|k| k.as_bytes().to_vec()),
            entry.instance,
            entry.title,
            entry.authors,
            entry.published_at,
            entry.updated_at,
        ],
    )?;
    Ok(())
}

/// Sets the state of a shelf entry (and its `updated_at` when `now` is given).
pub fn set_state(
    conn: &Connection,
    profile: ProfileId,
    content_key: &[u8],
    state: ShelfState,
    now: Option<i64>,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_shelf SET state = ?3, updated_at = coalesce(?4, updated_at)
          WHERE profile_id = ?1 AND book_key = ?2",
        params![profile.0, content_key, state.as_str(), now],
    )?;
    Ok(())
}

/// Deletes a shelf entry (its records are pushed as deletions from the outbox).
pub fn delete_entry(
    conn: &Connection,
    profile: ProfileId,
    content_key: &[u8],
) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM hub_shelf WHERE profile_id = ?1 AND book_key = ?2",
        params![profile.0, content_key],
    )?;
    Ok(())
}

/// Queues the shelf item of a book with all its annotations and its reading position:
/// after publishing (rows of a book removed from the library are then skipped by the
/// push) or taking it off the shelf (all of them become deletions).
pub fn enqueue_book(
    conn: &Connection,
    profile: ProfileId,
    content_key: &[u8],
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (?1, 'shelf_item', ?2)",
        params![profile.0, content_key],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key)
         SELECT profile_id, 'annotation', id FROM annotations
          WHERE profile_id = ?1 AND book_key = ?2",
        params![profile.0, content_key],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key)
         SELECT profile_id, 'position', book_key FROM reading_positions
          WHERE profile_id = ?1 AND book_key = ?2",
        params![profile.0, content_key],
    )?;
    Ok(())
}

/// The number of changes waiting to be pushed for `profile`.
pub fn outbox_len(conn: &Connection, profile: ProfileId) -> Result<i64, StorageError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM hub_outbox WHERE profile_id = ?1",
        [profile.0],
        |row| row.get(0),
    )?)
}

/// The last record `seq` pulled for `profile`.
pub fn last_seq(conn: &Connection, profile: ProfileId) -> Result<i64, StorageError> {
    Ok(conn
        .query_row(
            "SELECT last_seq FROM hub_accounts WHERE profile_id = ?1",
            [profile.0],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Stores the pull cursor of `profile`.
pub fn set_last_seq(conn: &Connection, profile: ProfileId, seq: i64) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_accounts SET last_seq = max(last_seq, ?2) WHERE profile_id = ?1",
        params![profile.0, seq],
    )?;
    Ok(())
}

/// Records the outcome of a sync: `Ok(time)` of a success, or the error's text.
pub fn record_sync(
    conn: &Connection,
    profile: ProfileId,
    outcome: Result<i64, String>,
) -> Result<(), StorageError> {
    match outcome {
        Ok(at) => conn.execute(
            "UPDATE hub_accounts SET synced_at = ?2, sync_error = NULL WHERE profile_id = ?1",
            params![profile.0, at],
        )?,
        Err(error) => conn.execute(
            "UPDATE hub_accounts SET sync_error = ?2 WHERE profile_id = ?1",
            params![profile.0, error],
        )?,
    };
    Ok(())
}

/// The content keys on any profile's hub shelf (not being removed): their marks are
/// kept even while this library lacks the book.
pub fn shelved_keys(conn: &Connection) -> Result<std::collections::HashSet<Vec<u8>>, StorageError> {
    let mut stmt =
        conn.prepare("SELECT DISTINCT book_key FROM hub_shelf WHERE state <> 'removing'")?;
    let rows = stmt.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::store::UserData;

    fn library(conn: &Connection) -> AccountKey {
        let url = HubUrl::parse("https://hub.example.org").unwrap();
        let key = AccountKey::new([4; 32]);
        save_library(
            conn,
            &url,
            AccountId::new([7; 16]),
            "home",
            &Secret::from_text("token"),
            &AccountKey::new([5; 32]),
            Some(&FirstAccount {
                profile: ProfileId::FIRST,
                name: "admin".into(),
                key: key.clone(),
                personal: PersonalKey {
                    key_id: 1,
                    key: AccountKey::new([3; 32]),
                },
                device: crate::hub_client::SignedIn {
                    account: AccountId::new([9; 16]),
                    device: 11,
                    token: Secret::from_text("device"),
                },
            }),
            100,
        )
        .unwrap();
        key
    }

    fn reader(conn: &Connection, id: i64) -> ProfileId {
        conn.execute(
            "INSERT INTO profiles (id, name, role, created_at) VALUES (?1, ?2, 'reader', 0)",
            params![id, format!("P{id}")],
        )
        .unwrap();
        ProfileId(id)
    }

    #[test]
    fn this_computer_is_a_device_only_by_choice() {
        let userdata = UserData::open_in_memory().unwrap();
        let conn = userdata.lock();
        library(&conn);
        let fresh = PersonalKey {
            key_id: 1,
            key: AccountKey::new([8; 32]),
        };
        // A member invited later holds no personal key here.
        let p = reader(&conn, 2);
        let invite = PendingInvite {
            id: AccountId::new([2; 16]),
            kind: InviteKind::New,
            expires_at: 1000,
        };
        save_invite(&conn, p, &AccountKey::new([1; 32]), &invite, 0).unwrap();
        assert!(personal_key_here(&conn, p, &fresh).unwrap().is_none());
        let device = crate::hub_client::SignedIn {
            account: AccountId::new([2; 16]),
            device: 5,
            token: Secret::from_text("t"),
        };
        set_last_seq(&conn, p, 40).unwrap();
        set_here(&conn, p, &device, Some(&fresh)).unwrap();
        let here = account(&conn, p).unwrap().unwrap();
        assert!(here.on_this_computer);
        assert_eq!(
            here.last_seq, 0,
            "their records are pulled again, opened now"
        );
        assert_eq!(
            personal_key_here(&conn, p, &fresh).unwrap().unwrap().key_id,
            1
        );
        conn.execute(
            "INSERT INTO hub_outbox (profile_id, kind, key) VALUES (2, 'annotation', 'a1')",
            [],
        )
        .unwrap();
        clear_here(&conn, p).unwrap();
        let gone = account(&conn, p).unwrap().unwrap();
        assert!(!gone.on_this_computer && gone.device.is_none() && gone.personal.is_none());
        let queued: i64 = conn
            .query_row(
                "SELECT count(*) FROM hub_outbox WHERE profile_id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(queued, 0);
        // The vault never carries the device or the key (checked in `vault`).
    }

    #[test]
    fn the_library_keeps_its_first_account_and_key_generations() {
        let userdata = UserData::open_in_memory().unwrap();
        let conn = userdata.lock();
        library(&conn);
        let saved = super::library(&conn).unwrap().unwrap();
        assert_eq!(saved.handle, "home");
        assert_eq!(saved.library_id, AccountId::new([7; 16]));
        assert!(!format!("{saved:?}").contains("token"));
        let owner = account(&conn, ProfileId::FIRST).unwrap().unwrap();
        assert!(owner.on_this_computer && !owner.hub_owner);
        assert_eq!(owner.device.as_ref().map(|d| d.0), Some(11));
        assert_eq!(owner.personal.as_ref().map(|p| p.key_id), Some(1));
        assert_eq!(owner.account, Some(AccountId::new([9; 16])));
        assert_eq!(owner.name.as_deref(), Some("admin"));
        assert_eq!(
            owner.keys_sent, 0,
            "the key reaches its phone at the first sync"
        );
        assert!(owner.on_hub());
        assert_eq!(current_library_key(&conn).unwrap().unwrap().0, 1);
        assert_eq!(
            add_library_key(&conn, &AccountKey::new([6; 32]), 200).unwrap(),
            2
        );
        let keys = library_keys(&conn).unwrap();
        assert_eq!(keys.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(
            current_library_key(&conn).unwrap().unwrap().1,
            AccountKey::new([6; 32])
        );
        forget_library(&conn).unwrap();
        assert!(super::library(&conn).unwrap().is_none());
        assert!(accounts(&conn).unwrap().is_empty());
        assert!(library_keys(&conn).unwrap().is_empty());
    }

    #[test]
    fn invited_accounts_join_from_the_list_and_go_when_missing_from_it() {
        let userdata = UserData::open_in_memory().unwrap();
        let mut conn = userdata.lock();
        library(&conn);
        let olga = reader(&conn, 2);
        let ivan = reader(&conn, 3);
        let invite = |id: u8, kind| PendingInvite {
            id: AccountId::new([id; 16]),
            kind,
            expires_at: 900,
        };
        save_invite(
            &conn,
            olga,
            &AccountKey::new([1; 32]),
            &invite(0x11, InviteKind::New),
            1,
        )
        .unwrap();
        save_invite(
            &conn,
            ivan,
            &AccountKey::new([2; 32]),
            &invite(0x22, InviteKind::New),
            1,
        )
        .unwrap();
        let pending = account(&conn, olga).unwrap().unwrap();
        assert_eq!(pending.account, None);
        assert!(!pending.on_hub());
        assert_eq!(pending.invite.as_ref().unwrap().kind, InviteKind::New);
        let listed = |id: u8, invite: Option<u8>, name: &str| ListedAccount {
            id: AccountId::new([id; 16]),
            name: name.to_owned(),
            devices: 2,
            last_seen_at: Some(50),
            invite: invite.map(|i| AccountId::new([i; 16])),
            expires_at: None,
            expiry_warning_at: None,
            delete_at: None,
        };
        // Olga redeemed her invite; Ivan did not yet.
        let changed = apply_account_list(
            &mut conn,
            &[listed(9, None, "admin"), listed(0xa1, Some(0x11), "olga")],
            60,
        )
        .unwrap();
        assert_eq!(changed, [olga]);
        let joined = account(&conn, olga).unwrap().unwrap();
        assert_eq!(joined.account, Some(AccountId::new([0xa1; 16])));
        assert_eq!(joined.name.as_deref(), Some("olga"));
        assert_eq!((joined.devices, joined.last_seen_at), (2, Some(50)));
        assert!(joined.invite.is_none());
        assert!(account(&conn, ivan).unwrap().unwrap().invite.is_some());
        // A reset keeps the key; a new invite after the account went gives a new key.
        save_invite(
            &conn,
            olga,
            &AccountKey::new([8; 32]),
            &invite(0x33, InviteKind::Reset),
            70,
        )
        .unwrap();
        assert_eq!(
            account(&conn, olga).unwrap().unwrap().key,
            AccountKey::new([1; 32])
        );
        clear_invite(&conn, olga).unwrap();
        // Olga left: missing from the list.
        let changed = apply_account_list(&mut conn, &[listed(9, None, "admin")], 80).unwrap();
        assert_eq!(changed, [olga]);
        let gone = account(&conn, olga).unwrap().unwrap();
        assert_eq!(gone.gone_at, Some(80));
        assert!(!gone.on_hub());
        save_invite(
            &conn,
            olga,
            &AccountKey::new([8; 32]),
            &invite(0x44, InviteKind::New),
            90,
        )
        .unwrap();
        let again = account(&conn, olga).unwrap().unwrap();
        assert_eq!((again.account, again.gone_at), (None, None));
        assert_eq!(again.key, AccountKey::new([8; 32]));
    }

    #[test]
    fn removals_wait_in_a_queue() {
        let userdata = UserData::open_in_memory().unwrap();
        let conn = userdata.lock();
        let account = Removal::Account(AccountId::new([1; 16]));
        let invite = Removal::Invite(AccountId::new([2; 16]));
        queue_removal(&conn, account).unwrap();
        queue_removal(&conn, invite).unwrap();
        queue_removal(&conn, account).unwrap();
        assert_eq!(removals(&conn).unwrap().len(), 2);
        removal_done(&conn, account).unwrap();
        assert_eq!(removals(&conn).unwrap(), [invite]);
    }

    #[test]
    fn the_outbox_gets_changes_of_shelf_books_only() {
        let userdata = UserData::open_in_memory().unwrap();
        let conn = userdata.lock();
        library(&conn);
        conn.execute(
            "INSERT INTO hub_shelf (profile_id, book_key, state, instance, title, authors, updated_at)
             VALUES (1, X'aa', 'published', 'Home', 'T', 'A', 1),
                    (1, X'cc', 'removing', 'Home', 'T', 'A', 1)",
            [],
        )
        .unwrap();
        let annotate = |id: &str, book: &str, reason: Option<&str>| {
            conn.execute(
                &format!(
                    "INSERT INTO annotations (id, profile_id, book_key, book_id, start_block,
                         start_offset, end_block, end_offset, text, prefix, suffix,
                         book_title, book_authors, created_at, updated_at, deleted_at,
                         deleted_reason)
                     VALUES (?1, 1, X'{book}', 1, 0, 0, 0, 1, 't', '', '', 'T', 'A', 1, 1,
                         ?2, ?3)"
                ),
                params![id, reason.map(|_| 1), reason],
            )
            .unwrap();
        };
        annotate("on-shelf", "aa", None);
        annotate("not-on-shelf", "bb", None);
        annotate("being-removed", "cc", None);
        annotate("book-removed", "aa", Some("book_removed"));
        annotate("deleted-by-user", "aa", Some("user"));
        conn.execute(
            "INSERT INTO reading_positions (profile_id, book_key, book_id, block, suffix,
                 progress, book_title, book_authors, updated_at)
             VALUES (1, X'aa', 1, 3, '', 10, 'T', 'A', 1), (1, X'bb', 1, 3, '', 10, 'T', 'A', 1)",
            [],
        )
        .unwrap();
        // An update of a shelf book's position is queued once.
        conn.execute("UPDATE reading_positions SET block = 4", [])
            .unwrap();

        let mut stmt = conn
            .prepare("SELECT kind, quote(key) FROM hub_outbox ORDER BY kind, key")
            .unwrap();
        let queued: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            queued,
            [
                ("annotation".to_owned(), "'deleted-by-user'".to_owned()),
                ("annotation".to_owned(), "'on-shelf'".to_owned()),
                ("position".to_owned(), "X'AA'".to_owned()),
            ]
        );

        // A member's profile with the book on its hub shelf: what is made here for it
        // stays here (V3 Phase 42, S6).
        conn.execute(
            "INSERT INTO profiles (id, name, role, created_at) VALUES (2, 'Anna', 'reader', 0)",
            [],
        )
        .unwrap();
        save_invite(
            &conn,
            ProfileId(2),
            &AccountKey::new([5; 32]),
            &PendingInvite {
                id: AccountId::new([6; 16]),
                kind: InviteKind::New,
                expires_at: 9,
            },
            0,
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO hub_shelf (profile_id, book_key, state, instance, title, authors, updated_at)
             VALUES (2, X'aa', 'published', 'Home', 'T', 'A', 1);
             INSERT INTO annotations (id, profile_id, book_key, book_id, start_block,
                 start_offset, end_block, end_offset, text, prefix, suffix, book_title,
                 book_authors, created_at, updated_at)
             VALUES ('annas', 2, X'aa', 1, 0, 0, 0, 1, 't', '', '', 'T', 'A', 1, 1);
             INSERT INTO reading_positions (profile_id, book_key, book_id, block, suffix,
                 progress, book_title, book_authors, updated_at)
             VALUES (2, X'aa', 1, 3, '', 10, 'T', 'A', 1);",
        )
        .unwrap();
        let members: i64 = conn
            .query_row(
                "SELECT count(*) FROM hub_outbox WHERE profile_id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(members, 0);

        // Leaving the account clears its shelf and outbox.
        forget_account(&conn, ProfileId::FIRST).unwrap();
        let left: i64 = conn
            .query_row(
                "SELECT (SELECT count(*) FROM hub_outbox)
                      + (SELECT count(*) FROM hub_shelf WHERE profile_id = 1)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }
}
