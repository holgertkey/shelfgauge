//! Pushing a profile's changes to the hub: the outbox (`hub_outbox`) as sealed
//! records. A book on a profile's hub shelf goes as this library's `delivery` record
//! under the account key, by the library's token; the annotations, positions and books
//! opened from book files of a person who chose this computer as their device go as
//! personal records (kind `p`) under their personal key (V3 Phase 42), by the
//! computer's device token of their account (V3 Phase 53.4). Anyone else's marks made
//! on this computer stay here (the outbox takes only theirs, `userdata.sqlite` v26).
//!
//! The user-data lock is never held during a hub call. A pushed entry leaves the
//! outbox only if its record still reads the same afterwards: a change made while the
//! push was on the way stays queued for the next one.
//!
//! A personal record goes with its base, the pull cursor as it was when the record was
//! read (everything up to it was merged here): the hub refuses it when it holds a
//! newer version, so a late push never replaces one (V3 Phase 53.6). A refused entry
//! stays in the outbox until a pull has merged that version ([`sync_once`]).

use rusqlite::{Connection, params};

use super::keys::{self, AccountKey, PersonalKey};
use super::records;
use super::store::{self, HubAccount, HubLibrary, ShelfEntry, ShelfKind, ShelfState};
use super::{ClientError, HubClient, OutRecord};
use crate::annotations::store::UserData;
use crate::hub::AccountId;
use crate::profiles::ProfileId;
use crate::storage::StorageError;

/// The most records in one push (the hub's limit is 500).
const BATCH: usize = 200;

/// The largest sealed record pushed (the hub's limit is 1 MiB); larger ones (a note
/// near `annotations.max_note_length` = 1 000 000) stay local.
pub(crate) const MAX_RECORD: usize = 1024 * 1024;

/// A failed push.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// The hub call failed.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The user-data database failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

impl SyncError {
    /// [`ClientError::is_other_hub`].
    pub fn is_other_hub(&self) -> bool {
        matches!(self, Self::Client(e) if e.is_other_hub())
    }
}

impl From<rusqlite::Error> for SyncError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Storage(e.into())
    }
}

/// The key of an outbox entry: an annotation id or a content key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OutboxKey {
    Text(String),
    Blob(Vec<u8>),
}

impl rusqlite::ToSql for OutboxKey {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        match self {
            Self::Text(t) => t.to_sql(),
            Self::Blob(b) => b.to_sql(),
        }
    }
}

/// An outbox entry with the records it is pushed as, as they read now.
#[derive(Debug, Clone)]
struct Pending {
    kind: &'static str,
    key: OutboxKey,
    records: Vec<Out>,
}

/// One record of an outbox entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Out {
    /// The hub's kind: `delivery` or `p`.
    kind: &'static str,
    /// The record id on the hub.
    id: String,
    /// The inner kind and id of a personal record.
    inner: Option<(&'static str, String)>,
    /// The plaintext; `None` deletes the record on the hub.
    plain: Option<Vec<u8>>,
}

impl Out {
    fn delivery(key: &AccountKey, content: &[u8], plain: Option<Vec<u8>>) -> Self {
        Self {
            kind: keys::DELIVERY_KIND,
            id: keys::shelf_id(key, content),
            inner: None,
            plain,
        }
    }

    fn personal(
        personal: &PersonalKey,
        kind: &'static str,
        id: String,
        plain: Option<Vec<u8>>,
    ) -> Self {
        Self {
            kind: keys::PERSONAL_KIND,
            id: personal.record_id(kind, &id),
            inner: Some((kind, id)),
            plain,
        }
    }

    /// Sealed for the hub; `seen` is the cursor up to which the account's records were
    /// merged here: the base of a personal record (deliveries have one writer).
    fn seal(
        &self,
        key: &AccountKey,
        personal: Option<&PersonalKey>,
        seen: i64,
    ) -> Result<OutRecord, ClientError> {
        let data = match (&self.plain, &self.inner, personal) {
            (None, ..) => None,
            (Some(plain), Some((kind, id)), Some(personal)) => {
                Some(personal.seal(kind, id, plain)?.1)
            }
            (Some(plain), None, _) => Some(keys::seal_record(key, self.kind, &self.id, plain)?),
            (Some(_), Some(_), None) => unreachable!("personal records only with the personal key"),
        };
        Ok(OutRecord {
            kind: self.kind,
            id: self.id.clone(),
            data,
            base: (self.kind == keys::PERSONAL_KIND).then_some(seen),
        })
    }
}

fn kind(name: &str) -> Option<&'static str> {
    ["shelf_item", "annotation", "position"]
        .into_iter()
        .find(|k| *k == name)
}

/// Which account a sync call is for: the library's token naming the account.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    /// The library's token.
    pub token: &'a crate::hub::Secret,
    /// The account's public id.
    pub id: &'a AccountId,
}

impl<'a> Target<'a> {
    /// The target of `account` of `library`; `None` while the account has no id on
    /// the hub (an invite not yet redeemed) or is gone.
    pub fn of(library: &'a HubLibrary, account: &'a HubAccount) -> Option<Self> {
        if account.gone_at.is_some() {
            return None;
        }
        Some(Self {
            token: &library.token,
            id: account.account.as_ref()?,
        })
    }
}

/// The records of an outbox entry as they read now; `personal` is the owner's
/// personal key (`None` for a member: their marks are never pushed from here).
fn current(
    conn: &Connection,
    profile: ProfileId,
    key: &AccountKey,
    personal: Option<&PersonalKey>,
    kind: &'static str,
    entry: &OutboxKey,
) -> Result<Option<Pending>, StorageError> {
    let records = match (kind, entry) {
        ("shelf_item", OutboxKey::Blob(content)) => {
            let plain = records::shelf_item(conn, profile, content)?;
            let shelf_kind = store::shelf_entry(conn, profile, content)?.map(|e| e.kind);
            match (plain, shelf_kind) {
                (Some(plain), Some(ShelfKind::Upload)) => {
                    vec![Out::delivery(key, content, Some(plain))]
                }
                // A book file's book: the owner's own shelf entry, which a member's
                // device keeps to itself.
                (Some(plain), _) => match personal {
                    Some(p) => vec![Out::personal(
                        p,
                        "shelf_item",
                        keys::content_id(content),
                        Some(plain),
                    )],
                    None => return Ok(None),
                },
                // Off the shelf: what it was goes (both when the entry is gone).
                (None, kind) => {
                    let mut out = Vec::new();
                    if kind != Some(ShelfKind::File) {
                        out.push(Out::delivery(key, content, None));
                    }
                    if let Some(p) = personal.filter(|_| kind != Some(ShelfKind::Upload)) {
                        out.push(Out::personal(
                            p,
                            "shelf_item",
                            keys::content_id(content),
                            None,
                        ));
                    }
                    out
                }
            }
        }
        // Off the shelf: a deletion. On it, a missing record (the book was removed
        // from the library, or the row purged) is no change of the person's: nothing
        // is pushed, so a rescan with a drive unmounted never deletes marks on the
        // devices.
        ("position", OutboxKey::Blob(content)) => {
            let Some(personal) = personal else {
                return Ok(None);
            };
            let plain = if records::on_shelf(conn, profile, content)? {
                match records::position(conn, profile, content)? {
                    Some(plain) => Some(plain),
                    None => return Ok(None),
                }
            } else {
                None
            };
            vec![Out::personal(
                personal,
                "position",
                keys::content_id(content),
                plain,
            )]
        }
        ("annotation", OutboxKey::Text(id)) => {
            let Some(personal) = personal else {
                return Ok(None);
            };
            let Some(content) = records::annotation_book(conn, profile, id)? else {
                return Ok(None);
            };
            let plain = if records::on_shelf(conn, profile, &content)? {
                match records::annotation(conn, profile, id)? {
                    Some(record) => Some(record.plain),
                    None => return Ok(None),
                }
            } else {
                None
            };
            vec![Out::personal(personal, "annotation", id.clone(), plain)]
        }
        _ => return Ok(None),
    };
    Ok(Some(Pending {
        kind,
        key: entry.clone(),
        records,
    }))
}

/// Up to `limit` outbox entries of `profile` with their records, without those of
/// `skip`.
fn pending(
    conn: &Connection,
    profile: ProfileId,
    key: &AccountKey,
    personal: Option<&PersonalKey>,
    skip: &[(&'static str, OutboxKey)],
    limit: usize,
) -> Result<Vec<Pending>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT kind, key FROM hub_outbox WHERE profile_id = ?1 ORDER BY kind, key LIMIT ?2",
    )?;
    let entries: Vec<(String, rusqlite::types::Value)> = stmt
        .query_map(params![profile.0, (limit + skip.len()) as i64], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for (name, value) in entries {
        let entry = match value {
            rusqlite::types::Value::Text(t) => OutboxKey::Text(t),
            rusqlite::types::Value::Blob(b) => OutboxKey::Blob(b),
            _ => continue,
        };
        if out.len() == limit || skip.iter().any(|(k, e)| *k == name && *e == entry) {
            continue;
        }
        match kind(&name) {
            Some(kind) => match current(conn, profile, key, personal, kind, &entry)? {
                Some(p) => out.push(p),
                None => forget(conn, profile, kind, &entry)?,
            },
            None => continue,
        }
    }
    Ok(out)
}

fn forget(
    conn: &Connection,
    profile: ProfileId,
    kind: &str,
    entry: &OutboxKey,
) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM hub_outbox WHERE profile_id = ?1 AND kind = ?2 AND key = ?3",
        params![profile.0, kind, entry],
    )?;
    Ok(())
}

/// What [`push`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pushed {
    /// Records the hub took.
    pub sent: usize,
    /// Outbox entries it refused because it holds a newer version: they wait for a
    /// pull ([`sync_once`]).
    pub refused: usize,
}

/// Pushes the outbox of `account`'s profile once; a refused entry stays in it and
/// holds up no other.
///
/// Runs blocking HTTP: call it on a blocking thread.
pub fn push(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
) -> Result<Pushed, SyncError> {
    let profile = account.profile;
    let personal = personal_key(userdata, account)?;
    let personal = personal.as_ref();
    let mut pushed = 0;
    let mut refused = Vec::new();
    // Each round empties at least one entry, finds one refused (left out of the next
    // rounds) or stops: a record changed during every push would otherwise keep the
    // loop going.
    for _ in 0..1000 {
        let (batch, seen) = {
            let conn = userdata.lock();
            let batch = pending(&conn, profile, &account.key, personal, &refused, BATCH)?;
            (batch, store::last_seq(&conn, profile)?)
        };
        if batch.is_empty() {
            break;
        }
        let mut out = Vec::with_capacity(batch.len());
        let mut too_large = 0;
        // Where each entry's records are in `out`.
        let mut places = Vec::with_capacity(batch.len());
        for p in &batch {
            let sealed = (p.records.iter())
                .map(|r| r.seal(&account.key, personal, seen))
                .collect::<Result<Vec<_>, _>>()?;
            if (sealed.iter()).any(|r| r.data.as_ref().is_some_and(|d| d.len() > MAX_RECORD)) {
                too_large += 1;
                places.push(out.len()..out.len());
                continue;
            }
            places.push(out.len()..out.len() + sealed.len());
            out.extend(sealed);
        }
        let taken = if out.is_empty() {
            Vec::new()
        } else {
            push_records(userdata, client, target, account, out, seen)?
        };
        let conn = userdata.lock();
        let mut done = 0;
        for (p, place) in batch.iter().zip(places) {
            if !taken[place].iter().all(|t| *t) {
                refused.push((p.kind, p.key.clone()));
                done += 1;
                continue;
            }
            let now = current(&conn, profile, &account.key, personal, p.kind, &p.key)?;
            if now.is_none_or(|n| n.records == p.records) {
                forget(&conn, profile, p.kind, &p.key)?;
                done += 1;
            }
        }
        if too_large > 0 {
            tracing::warn!(
                profile = profile.0,
                count = too_large,
                "records too large for the hub stay on this library"
            );
        }
        pushed += taken.iter().filter(|t| **t).count();
        if done == 0 {
            break;
        }
    }
    let refused = refused.len();
    if pushed + refused > 0 {
        tracing::debug!(
            profile = profile.0,
            count = pushed,
            refused,
            "records pushed"
        );
    }
    Ok(Pushed {
        sent: pushed,
        refused,
    })
}

/// The most pushes of one [`push_merged`]: the first, and two after a pull.
const PUSHES: usize = 3;

/// Pushes the outbox of `account`'s profile; while the hub refuses entries for a newer
/// version, pulls and merges it (the entry goes, or stays as the newer one) and pushes
/// again, at most [`PUSHES`] times: what is refused even then waits for the next sync.
/// What was pushed, pulled and merged is added to `report`. Runs blocking HTTP.
fn push_merged(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
    book_id: &dyn Fn(&[u8]) -> Option<i64>,
    instance: &str,
    report: &mut Report,
) -> Result<(), SyncError> {
    for n in 1..=PUSHES {
        let pushed = push(userdata, target, account, client)?;
        report.pushed += pushed.sent;
        if pushed.refused == 0 || n == PUSHES {
            break;
        }
        pull(userdata, target, account, client, book_id, instance, report)?;
    }
    Ok(())
}

/// Moves the pull cursor of `profile` over this library's own push, answered with
/// `seqs`: as far as they follow `seen` (the cursor before the push) without a gap,
/// nobody else changed the account, so everything up to there is known here. Without
/// this, the second save of a place before the next pull would be refused for the
/// first one. After a gap the cursor stays: another client's change is in it and must
/// be pulled.
fn skip_own(
    userdata: &UserData,
    profile: ProfileId,
    seen: i64,
    seqs: &[Option<i64>],
) -> Result<i64, StorageError> {
    let mut known = seen;
    for seq in seqs.iter().flatten().filter(|s| **s > seen) {
        if *seq != known + 1 {
            break;
        }
        known = *seq;
    }
    if known > seen {
        store::set_last_seq(&userdata.lock(), profile, known)?;
    }
    Ok(known)
}

/// Pushes `records` only this library writes by its token, and moves the cursor over
/// them ([`skip_own`]).
fn push_own(
    userdata: &UserData,
    client: &HubClient,
    target: Target<'_>,
    profile: ProfileId,
    records: &[OutRecord],
) -> Result<(), SyncError> {
    let seen = store::last_seq(&userdata.lock(), profile)?;
    let seqs = client.push(target.token, Some(target.id), records)?;
    skip_own(userdata, profile, seen, &seqs)?;
    Ok(())
}

/// Pushes `records` of `account`: its personal records by this computer's device
/// token (V3 Phase 53.4: the person's own device, never the library), the rest
/// (deliveries) by the library's token. Without a device token yet (the former owner
/// of a library of 0.27, until the round gets one) everything goes by the library's
/// token, which the hub accepts for its owner account only.
/// A device token the hub refuses (the person removed this computer from their
/// devices elsewhere) ends "this computer is my device" here ([`signed_out`]); the
/// library's token is untouched.
/// Answers for each record whether it needs no other push: `false` for one the hub
/// refused for a newer version. `seen` is the cursor the records were read at.
fn push_records(
    userdata: &UserData,
    client: &HubClient,
    target: Target<'_>,
    account: &HubAccount,
    records: Vec<OutRecord>,
    seen: i64,
) -> Result<Vec<bool>, SyncError> {
    let Some((_, token)) = &account.device else {
        let seqs = client.push(target.token, Some(target.id), &records)?;
        skip_own(userdata, account.profile, seen, &seqs)?;
        return Ok(seqs.iter().map(Option::is_some).collect());
    };
    let mut taken = vec![true; records.len()];
    let (personal, library): (Vec<_>, Vec<_>) = records
        .into_iter()
        .enumerate()
        .partition(|(_, r)| r.kind == keys::PERSONAL_KIND);
    let mut seen = seen;
    if !library.is_empty() {
        let library: Vec<_> = library.into_iter().map(|(_, r)| r).collect();
        let seqs = client.push(target.token, Some(target.id), &library)?;
        seen = skip_own(userdata, account.profile, seen, &seqs)?;
    }
    if !personal.is_empty() {
        let (places, personal): (Vec<_>, Vec<_>) = personal.into_iter().unzip();
        match client.push(token, None, &personal) {
            Err(e) if e.is_unauthorized() => signed_out(userdata, account.profile)?,
            answer => {
                let seqs = answer?;
                skip_own(userdata, account.profile, seen, &seqs)?;
                for (place, seq) in places.into_iter().zip(seqs) {
                    taken[place] = seq.is_some();
                }
            }
        }
    }
    Ok(taken)
}

/// Ends "this computer is my device" for `profile` after the hub refused its device
/// token: the personal key and the token here are deleted (the person removed this
/// computer from their devices, or their account was reset), and the admin log says
/// so. Never touches the library's token.
pub fn signed_out(userdata: &UserData, profile: ProfileId) -> Result<(), StorageError> {
    let conn = userdata.lock();
    store::clear_here(&conn, profile)?;
    crate::profiles::admin_log::record(
        &conn,
        Some(profile),
        crate::profiles::admin_log::Act::DeviceHereOff,
        "signed out on the hub",
        crate::annotations::now(),
    )?;
    tracing::info!(
        profile = profile.0,
        "this computer was signed out on the hub"
    );
    Ok(())
}

/// How often an account read only on this computer shows the hub it is in use: the
/// hub deletes a member account none of whose devices made a request for its
/// inactivity days (at least weeks), and the library's token keeps none alive.
pub const KEEP_ALIVE: i64 = 6 * 3600;

/// When each device of this computer last showed itself (by the SHA-256 of its token:
/// device ids repeat across hubs; Unix seconds).
static SHOWN: std::sync::Mutex<Option<std::collections::HashMap<[u8; 32], i64>>> =
    std::sync::Mutex::new(None);

/// Readies "this computer is my device" for `account` before a sync (V3 Phase 53.4)
/// and answers the account as it is then:
///
/// - the former owner of a library of 0.27 (`hub_owner`) gets a device token: a
///   pairing made with the library's token is redeemed here, then the hub turns the
///   owner account into an ordinary one; a step that fails (the account at its device
///   limit, the hub away) is tried again at the next round and holds up nothing;
/// - a device of this computer makes one request every [`KEEP_ALIVE`], so an account
///   read only here does not expire; a refusal signs it out ([`signed_out`]).
///
/// Runs blocking HTTP.
pub fn ready_here(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
    library_name: &str,
    now: i64,
) -> Result<HubAccount, SyncError> {
    let reread = |userdata: &UserData| -> Result<HubAccount, SyncError> {
        Ok(store::account(&userdata.lock(), account.profile)?.unwrap_or_else(|| account.clone()))
    };
    if account.hub_owner {
        // Each step is tried again at the next round until it is done; meanwhile the
        // library's token still writes for the owner account (the hub's 0.27 rule),
        // so nothing waits for it.
        if account.device.is_none() {
            match pair_owner(userdata, target, account, client, library_name) {
                Ok(device) => store::set_device_here(&userdata.lock(), account.profile, &device)?,
                Err(e) => {
                    tracing::info!(error = %e, "this computer is not the owner's device yet");
                    return Ok(account.clone());
                }
            }
        }
        match client.release_owner(target.token) {
            Ok(()) => {
                store::owner_released(&userdata.lock(), account.profile)?;
                tracing::info!(
                    profile = account.profile.0,
                    "the owner account is an ordinary account with this computer as its device"
                );
            }
            Err(e) => tracing::info!(error = %e, "the hub keeps the owner account for now"),
        }
        return reread(userdata);
    }
    if let Some((_, token)) = &account.device {
        let due = {
            use sha2::Digest as _;
            let id: [u8; 32] = sha2::Sha256::digest(token.as_str().as_bytes()).into();
            let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
            let shown = shown.get_or_insert_with(Default::default);
            let due = shown.get(&id).is_none_or(|at| now - at >= KEEP_ALIVE);
            if due {
                shown.insert(id, now);
            }
            due
        };
        if due {
            match client.devices(token) {
                Ok(_) => {}
                Err(e) if e.is_unauthorized() => {
                    signed_out(userdata, account.profile)?;
                    return reread(userdata);
                }
                // Only a refusal changes anything; the next round tries again.
                Err(e) => tracing::info!(error = %e, "this computer's device was not seen"),
            }
        }
    }
    Ok(account.clone())
}

/// The owner account's pairing redeemed here (a 0.27 library): the computer's device.
fn pair_owner(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
    library_name: &str,
) -> Result<super::SignedIn, SyncError> {
    let personal = personal_key(userdata, account)?;
    let slots = keys::slots(&account.key, personal.as_ref());
    let pairing = client.create_pairing(target.token, &slots)?;
    let (device, _) = client.pair(&pairing.secret)?;
    let name = keys::seal_device_name(&account.key, &device_label(library_name))
        .map_err(ClientError::from)?;
    if let Err(e) = client.rename_device(&device.token, device.device, &name) {
        tracing::info!(error = %e, "cannot name this computer's device");
    }
    Ok(device)
}

/// The name this computer's device gets on a person's list of devices.
pub fn device_label(library_name: &str) -> String {
    if library_name.is_empty() {
        "The library's computer".to_owned()
    } else {
        format!("{library_name} (the library's computer)")
    }
}

/// The personal key this library holds for `account`: only while the person chose
/// this computer as their device (made now if there is none yet), V3 Phase 53.4.
pub fn personal_key(
    userdata: &UserData,
    account: &HubAccount,
) -> Result<Option<PersonalKey>, SyncError> {
    if !account.on_this_computer {
        return Ok(None);
    }
    if let Some(p) = &account.personal {
        return Ok(Some(p.clone()));
    }
    let fresh = PersonalKey::generate().map_err(ClientError::from)?;
    Ok(store::personal_key_here(
        &userdata.lock(),
        account.profile,
        &fresh,
    )?)
}

/// What [`take_down`] came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakenDown {
    /// The book is off the hub.
    Done,
    /// The hub holds a newer version of a mark: to be merged here before it goes there
    /// (a full sync does both).
    NewerOnHub,
    /// The hub could not be reached or refused.
    Failed,
}

/// Deletes the publication of a book being removed from the shelf, pushes the
/// deletions (the delivery, the marks, and a device's release of it) and forgets the
/// entry; unless it is done, the entry stays `removing` for the next sync. A book on the shelf as files only has
/// no copy on the hub. Runs blocking HTTP.
pub fn take_down(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
    entry: &ShelfEntry,
) -> TakenDown {
    if let Some(id) = entry
        .publication
        .as_ref()
        .filter(|_| entry.kind == ShelfKind::Upload && entry.own)
        && let Err(e) = client.delete_publication(target.token, id)
    {
        tracing::info!(error = %e, "the hub did not delete a publication");
        return TakenDown::Failed;
    }
    match push(userdata, target, account, client) {
        Ok(pushed) if pushed.refused > 0 => return TakenDown::NewerOnHub,
        Ok(_) => {}
        Err(e) => {
            tracing::info!(error = %e, "push after removing failed");
            return TakenDown::Failed;
        }
    }
    // The release that asked for it, if a device wrote one.
    let release = OutRecord {
        kind: keys::SHELF_RELEASE_KIND,
        id: keys::shelf_id(&account.key, &entry.content_key),
        data: None,
        base: None,
    };
    if let Err(e) = push_own(userdata, client, target, account.profile, &[release]) {
        tracing::info!(error = %e, "deleting a release after removing failed");
        return TakenDown::Failed;
    }
    let conn = userdata.lock();
    // Unless it was published again meanwhile.
    match store::shelf_entry(&conn, account.profile, &entry.content_key) {
        Ok(Some(now)) if now.state == ShelfState::Removing => {
            if let Err(e) = store::delete_entry(&conn, account.profile, &entry.content_key) {
                tracing::error!(error = %e, "cannot write the hub shelf");
            }
        }
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, "cannot read the hub shelf"),
    }
    TakenDown::Done
}

/// Marks this library's publications that the hub no longer has as expired (books on
/// the shelf as files never were there and do not expire). Runs blocking HTTP.
pub fn check_expired(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
) -> Result<usize, SyncError> {
    let on_hub = client.publications(target.token)?;
    let conn = userdata.lock();
    let mut expired = 0;
    for entry in store::shelf(&conn, account.profile)? {
        if entry.own
            && entry.kind == ShelfKind::Upload
            && entry.state == ShelfState::Published
            && entry.publication.is_some_and(|id| !on_hub.contains(&id))
        {
            store::set_state(
                &conn,
                account.profile,
                &entry.content_key,
                ShelfState::Expired,
                None,
            )?;
            expired += 1;
        }
    }
    if expired > 0 {
        tracing::info!(
            profile = account.profile.0,
            count = expired,
            "publications expired on the hub"
        );
    }
    Ok(expired)
}

/// What [`sync_once`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Records pushed.
    pub pushed: usize,
    /// Records pulled.
    pub pulled: usize,
    /// Records that changed this library.
    pub merged: usize,
    /// Content keys of the books whose annotations changed (for the Markdown export).
    pub annotated: std::collections::BTreeSet<Vec<u8>>,
}

/// Pulls everything after `account`'s last `seq` and merges it; `book_id` finds the
/// library's book with a content key, `instance` is this library's mark on the shelf (`shelf_mark`). Runs
/// blocking HTTP.
pub fn pull(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
    book_id: &dyn Fn(&[u8]) -> Option<i64>,
    instance: &str,
    report: &mut Report,
) -> Result<(), SyncError> {
    let profile = account.profile;
    let personal = personal_key(userdata, account)?;
    let mut since = store::last_seq(&userdata.lock(), profile)?;
    loop {
        let page = client.pull(target.token, Some(target.id), since)?;
        let conn = userdata.lock();
        let tx = conn.unchecked_transaction()?;
        let now = crate::annotations::now();
        for record in &page.records {
            report.pulled += 1;
            // Requests are kept with the cursor, so none is lost if serving fails.
            super::requests::keep_pulled(&tx, profile, &account.key, record, now)?;
            // A member's personal records: kept sealed, never opened here.
            if personal.is_none() {
                super::backup::keep(&tx, target.id, record)?;
            }
            match super::merge::apply(
                &tx,
                profile,
                &account.key,
                personal.as_ref(),
                record,
                book_id,
                instance,
            )? {
                super::merge::Applied::Kept => {}
                super::merge::Applied::Annotation(content) => {
                    report.merged += 1;
                    report.annotated.insert(content);
                }
                _ => report.merged += 1,
            }
        }
        store::set_last_seq(&tx, profile, page.seq)?;
        tx.commit()?;
        if !page.more || page.seq <= since {
            break;
        }
        since = page.seq;
    }
    Ok(())
}

/// Hands the library key generations the account has not got yet to it as
/// `library_key` records (the library is the only writer of these), newest last, each
/// with the library's name `library_name`; all of them again when the name sent last
/// differs (a rename), so every device shows the current name. Answers how many. Every
/// key this library hands to its members goes through here. Runs blocking HTTP.
pub fn send_library_keys(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
    library_name: &str,
) -> Result<usize, SyncError> {
    let generations = store::library_keys(&userdata.lock())?;
    let renamed = account.name_sent.as_deref() != Some(library_name);
    let missing: Vec<_> = generations
        .iter()
        .filter(|(key_id, _)| renamed || *key_id > account.keys_sent)
        .collect();
    let Some(newest) = missing.last().map(|(key_id, _)| *key_id) else {
        return Ok(0);
    };
    let now = crate::annotations::now();
    let out = missing
        .iter()
        .map(|(key_id, key)| {
            let id = keys::library_key_id(*key_id);
            let plain = keys::library_key_plain(*key_id, key, now, library_name);
            Ok(OutRecord {
                kind: keys::LIBRARY_KEY_KIND,
                data: Some(keys::seal_record(
                    &account.key,
                    keys::LIBRARY_KEY_KIND,
                    &id,
                    &plain,
                )?),
                id,
                base: None,
            })
        })
        .collect::<Result<Vec<_>, getrandom::Error>>()
        .map_err(ClientError::from)?;
    push_own(userdata, client, target, account.profile, &out)?;
    store::set_keys_sent(&userdata.lock(), account.profile, newest, library_name)?;
    Ok(out.len())
}

/// `sent`, or 0 when the hub refused it for a suspension (kept in `suspended`).
fn unless_suspended(
    sent: Result<usize, SyncError>,
    suspended: &mut Option<ClientError>,
) -> Result<usize, SyncError> {
    match sent {
        Err(SyncError::Client(e)) if e.code() == Some("suspended") => {
            *suspended = Some(e);
            Ok(0)
        }
        other => other,
    }
}

/// One full sync of `account`: hand it newer library keys, push the outbox (merging
/// first what the hub holds newer), finish
/// removals, pull and merge, finish the removals the pull started (a member took a
/// book off the Bookshelf), notice expired publications; records the outcome on the
/// account. `instance` is this library's mark on the shelf (its id), `library_name` the name
/// the devices show (empty: its short address). Runs blocking HTTP.
#[allow(clippy::too_many_arguments)]
pub fn sync_once(
    userdata: &UserData,
    target: Target<'_>,
    account: &HubAccount,
    client: &HubClient,
    book_id: &dyn Fn(&[u8]) -> Option<i64>,
    instance: &str,
    library_name: &str,
    now: i64,
) -> Result<Report, SyncError> {
    let mut report = Report::default();
    // A suspension refuses sending but not reading: the outbox waits, the pull goes
    // on, and the sync ends with the refusal (shown on the profile page).
    let mut suspended = None;
    let account = &ready_here(userdata, target, account, client, library_name, now)?;
    let result = (|| {
        // An account the admin deleted gets no new library key while it waits for the
        // hub to delete it (V3 S5): a removal is often followed by a key change.
        if account.delete_at.is_none() {
            let keys = send_library_keys(userdata, target, account, client, library_name);
            report.pushed += unless_suspended(keys, &mut suspended)?;
        }
        let pushed = push_merged(
            userdata,
            target,
            account,
            client,
            book_id,
            instance,
            &mut report,
        );
        unless_suspended(pushed.map(|()| 0), &mut suspended)?;
        let removing = |userdata: &UserData| -> Result<Vec<ShelfEntry>, SyncError> {
            Ok(store::shelf(&userdata.lock(), account.profile)?
                .into_iter()
                .filter(|e| e.state == ShelfState::Removing)
                .collect())
        };
        let before = removing(userdata)?;
        if suspended.is_none() {
            for entry in &before {
                take_down(userdata, target, account, client, entry);
            }
        }
        pull(
            userdata,
            target,
            account,
            client,
            book_id,
            instance,
            &mut report,
        )?;
        // A member who took a book off their Bookshelf: its publication goes in this
        // round, not the next.
        for entry in removing(userdata)?
            .iter()
            .filter(|_| suspended.is_none())
            .filter(|e| !before.iter().any(|b| b.content_key == e.content_key))
        {
            let done = take_down(userdata, target, account, client, entry) == TakenDown::Done;
            tracing::info!(
                profile = account.profile.0,
                done,
                by_member = true,
                "book taken off the hub shelf"
            );
        }
        check_expired(userdata, target, account, client)?;
        match suspended.take() {
            Some(e) => Err(SyncError::Client(e)),
            None => Ok(()),
        }
    })();
    let outcome = match &result {
        Ok(()) => Ok(now),
        Err(SyncError::Client(e)) => Err(e.user_text()),
        Err(e) => Err(e.to_string()),
    };
    store::record_sync(&userdata.lock(), account.profile, outcome)?;
    result.map(|()| report)
}
