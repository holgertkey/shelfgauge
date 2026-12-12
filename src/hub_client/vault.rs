//! The library's recovery code and its vault on the hub (V3 Phase 48.1, concept
//! section 3.7, decision 18, S36).
//!
//! - **The code** has the form of a person's recovery code
//!   ([`shelfgauge_core::recovery::RecoveryCode`]: 130 random bits, grouped, typos in
//!   grouping forgiven) but is the library's, separate from the owner's personal code.
//!   HKDF-SHA256 of its canonical text (no salt, as a person's: the code is random and
//!   long, and a library being restored knows only its handle) gives the **recovery
//!   login** (info [`LOGIN_INFO`]; the hub keeps its SHA-256) and the **vault key**
//!   (info [`VAULT_INFO`]). This library keeps only the vault key, never the code nor
//!   its login.
//! - **The vault** holds what the library's place on its hub cannot be rebuilt from:
//!   the rows of the tables in [`PARTS`], with only the columns named there (never a
//!   token, a PIN or password, the owner's personal key or a recovery code a member
//!   trusted to the library: the code restores the library, not anybody's personal
//!   data). JSON (format [`FORMAT`] version [`VERSION`], with the schema version of
//!   `userdata.sqlite` it was made from), compressed (raw deflate) and sealed with
//!   AES-256-GCM under the vault key as a record of kind [`VAULT_KIND`]. A round uploads it only when its contents
//!   changed ([`sync`]); [`make_code`] makes a new code and uploads at once.
//! - **A restore** ([`restore`]) writes the rows into a fresh library (only the owner
//!   profile, no hub library): columns this build does not have are left out, so a
//!   vault of an older build still restores. The owner gets no personal key: it is
//!   marked missing until the owner brings it back with their own recovery code
//!   ([`bring_back_owner_key`]) or starts their notes anew ([`start_owner_anew`]).
//!
//! Never logged: the code, its keys, the vault's contents.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use shelfgauge_core::recovery::{CODE_RANDOM_LEN, RecoveryCode};

use super::keys::{self, AccountKey, PersonalKey};
use super::store::HubLibrary;
use super::sync::SyncError;
use super::{ClientError, HubClient, HubUrl, VaultState};
use crate::annotations::store::UserData;
use crate::hub::{AccountId, Secret};
use crate::profiles::ProfileId;
use crate::storage::StorageError;

/// The HKDF info of the library code's recovery login.
pub const LOGIN_INFO: &[u8] = b"shelfgauge library recovery login key";

/// The HKDF info of the library code's vault key.
pub const VAULT_INFO: &[u8] = b"shelfgauge library vault key";

/// The record kind the vault is sealed as.
pub const VAULT_KIND: &str = "library_vault";

/// The vault's format name.
pub const FORMAT: &str = "shelfgauge-library-vault";

/// The vault format version this build writes and reads.
pub const VERSION: u32 = 1;

/// The most bytes of JSON an opened vault may hold.
pub const MAX_PLAIN_BYTES: u64 = 256 * 1024 * 1024;

/// The rows of profiles whose account is on the hub (the others are local only).
const ON_HUB: &str = "account_id IS NOT NULL AND gone_at IS NULL";

/// A table the vault takes rows of.
#[derive(Debug, Clone, Copy)]
pub struct Part {
    /// The table.
    pub table: &'static str,
    /// The columns taken; empty: all of them.
    pub columns: &'static [&'static str],
    /// The rows taken (an SQL condition); empty: all of them.
    pub filter: &'static str,
}

/// What the vault takes, in the order a restore writes it.
pub const PARTS: &[Part] = &[
    // The profiles of the accounts on the hub: names and looks, no PIN or password.
    Part {
        table: "profiles",
        columns: &[
            "id",
            "name",
            "color",
            "role",
            "share_activity",
            "settings",
            "sort",
            "created_at",
            "hub_only",
        ],
        filter: "id IN (SELECT profile_id FROM hub_accounts
                        WHERE account_id IS NOT NULL AND gone_at IS NULL)",
    },
    // The library on its hub, without its token (a restore gets a new one).
    Part {
        table: "hub_library",
        columns: &["id", "hub_url", "library_id", "handle", "created_at"],
        filter: "",
    },
    Part {
        table: "hub_library_keys",
        columns: &[],
        filter: "",
    },
    Part {
        table: "hub_library_keypairs",
        columns: &[],
        filter: "",
    },
    // The card's text (it is published again).
    Part {
        table: "hub_card",
        columns: &["id", "name", "description", "languages", "mode"],
        filter: "",
    },
    // Each account's id and key; never the owner's personal key, a trusted code or a
    // sync cursor (a restore pulls everything again).
    Part {
        table: "hub_accounts",
        columns: &[
            "profile_id",
            "role",
            "account_id",
            "account_key",
            "name",
            "created_at",
        ],
        filter: ON_HUB,
    },
    // What is on whose shelf with which publication, so nothing is sent twice.
    Part {
        table: "hub_shelf",
        columns: &[],
        filter: "profile_id IN (SELECT profile_id FROM hub_accounts
                                WHERE account_id IS NOT NULL AND gone_at IS NULL)",
    },
    Part {
        table: "hub_lent",
        columns: &[],
        filter: "",
    },
    Part {
        table: "hub_audience_keys",
        columns: &[],
        filter: "",
    },
    // The grants: their keys and tokens (the hub keeps only hashes of the tokens).
    Part {
        table: "hub_grants",
        columns: &[],
        filter: "",
    },
    // What the library shows its members and other libraries.
    Part {
        table: "showcase_folders",
        columns: &[],
        filter: "",
    },
    Part {
        table: "audience_folders",
        columns: &[],
        filter: "",
    },
    Part {
        table: "sharing",
        columns: &[],
        filter: "",
    },
];

/// The two keys of a library's recovery code. `Debug` hides them.
#[derive(Clone, PartialEq, Eq)]
pub struct CodeKeys {
    /// The key whose SHA-256 the hub compares when the library is restored.
    pub login_key: [u8; 32],
    /// The key that seals the vault.
    pub vault_key: AccountKey,
}

impl std::fmt::Debug for CodeKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CodeKeys(..)")
    }
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes any key");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// The recovery login and vault key of the library's `code` (HKDF-SHA256, RFC 5869,
/// one block each).
///
/// # Examples
///
/// ```
/// use shelfgauge::hub_client::vault::code_keys;
/// use shelfgauge_core::recovery::RecoveryCode;
///
/// let code = RecoveryCode::parse("0000-0000-0000-0000-0000-0000-00").unwrap();
/// let keys = code_keys(&code);
/// assert_ne!(&keys.login_key, keys.vault_key.as_bytes());
/// // Not the keys of a person's code of the same text.
/// assert_ne!(keys.login_key, code.keys().login_key);
/// ```
pub fn code_keys(code: &RecoveryCode) -> CodeKeys {
    let prk = hmac_sha256(&[0; 32], &[code.as_str().as_bytes()]);
    CodeKeys {
        login_key: hmac_sha256(&prk, &[LOGIN_INFO, &[1]]),
        vault_key: AccountKey::new(hmac_sha256(&prk, &[VAULT_INFO, &[1]])),
    }
}

/// Why a vault was not made or restored.
#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    /// The user-data database failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The hub call failed.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The vault does not open with this code, or is not a vault.
    #[error("the vault does not open with this code")]
    WrongCode,
    /// The vault was made by a newer shelfgauge.
    #[error("the vault was made by a newer shelfgauge; update shelfgauge first")]
    Newer,
    /// The vault is of another library than the hub restored.
    #[error("the vault is of another library")]
    OtherLibrary,
    /// The library is on a hub already, or has profiles of its own besides the owner.
    #[error(
        "restore into a fresh library: it must not be on a hub, and have no profiles but \
         the owner's"
    )]
    NotFresh,
    /// No random numbers.
    #[error("no random numbers: {0}")]
    Random(String),
}

impl From<rusqlite::Error> for VaultError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Storage(e.into())
    }
}

impl From<getrandom::Error> for VaultError {
    fn from(e: getrandom::Error) -> Self {
        Self::Random(e.to_string())
    }
}

/// The plaintext of a vault.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Vault {
    /// Always [`FORMAT`].
    pub format: String,
    /// The format version.
    pub version: u32,
    /// The `userdata.sqlite` schema version the rows were read from.
    pub schema: u32,
    /// When it was made (Unix seconds).
    pub made_at: i64,
    /// The rows by table: each row its columns' values (`null`, a number, a string,
    /// or `{"b": base64}` for a blob).
    pub tables: BTreeMap<String, Vec<BTreeMap<String, serde_json::Value>>>,
}

impl Vault {
    /// The SHA-256 of its rows (what a round compares to upload only a change).
    pub fn hash(&self) -> [u8; 32] {
        let bytes = serde_json::to_vec(&self.tables).expect("JSON of values");
        Sha256::digest(&bytes).into()
    }

    /// Its JSON compressed (raw deflate), sealed under `key` with a fresh nonce.
    pub fn seal(&self, key: &AccountKey) -> Result<Vec<u8>, VaultError> {
        use std::io::Write as _;
        let json = serde_json::to_vec(self).expect("JSON of values");
        let mut deflate =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        deflate
            .write_all(&json)
            .map_err(|e| VaultError::Random(format!("compressing the vault: {e}")))?;
        let plain = deflate
            .finish()
            .map_err(|e| VaultError::Random(format!("compressing the vault: {e}")))?;
        Ok(keys::seal_record(key, VAULT_KIND, "", &plain)?)
    }

    /// Opens a vault sealed by [`Vault::seal`] (at most [`MAX_PLAIN_BYTES`] of JSON).
    pub fn open(key: &AccountKey, sealed: &[u8]) -> Result<Self, VaultError> {
        use std::io::Read as _;
        let plain =
            keys::open_record(key, VAULT_KIND, "", sealed).map_err(|_| VaultError::WrongCode)?;
        let mut json = Vec::new();
        flate2::read::DeflateDecoder::new(plain.as_slice())
            .take(MAX_PLAIN_BYTES + 1)
            .read_to_end(&mut json)
            .map_err(|_| VaultError::WrongCode)?;
        if json.len() as u64 > MAX_PLAIN_BYTES {
            return Err(VaultError::WrongCode);
        }
        let vault: Self = serde_json::from_slice(&json).map_err(|_| VaultError::WrongCode)?;
        if vault.format != FORMAT {
            return Err(VaultError::WrongCode);
        }
        if vault.version > VERSION || vault.schema > crate::annotations::store::SCHEMA_VERSION {
            return Err(VaultError::Newer);
        }
        Ok(vault)
    }

    /// The library's public id and handle the vault names.
    pub fn library(&self) -> Option<(AccountId, String)> {
        let row = self.tables.get("hub_library")?.first()?;
        let id = match row.get("library_id")? {
            serde_json::Value::Object(o) => o.get("b")?.as_str()?,
            _ => return None,
        };
        let id: [u8; 16] = STANDARD.decode(id).ok()?.try_into().ok()?;
        let handle = row.get("handle")?.as_str()?.to_owned();
        Some((AccountId::new(id), handle))
    }
}

/// A database value as JSON: `null`, a number, a string, or `{"b": base64}` for a
/// blob.
fn cell(value: ValueRef<'_>) -> serde_json::Value {
    match value {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => serde_json::json!(i),
        ValueRef::Real(f) => serde_json::json!(f),
        ValueRef::Text(t) => serde_json::json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => serde_json::json!({ "b": STANDARD.encode(b) }),
    }
}

/// The database value of a JSON [`cell`].
fn value(cell: &serde_json::Value) -> Option<Value> {
    Some(match cell {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Value::Integer(i),
            None => Value::Real(n.as_f64()?),
        },
        serde_json::Value::String(s) => Value::Text(s.clone()),
        serde_json::Value::Object(o) => Value::Blob(STANDARD.decode(o.get("b")?.as_str()?).ok()?),
        _ => return None,
    })
}

/// The columns of `table` in this build's schema.
fn columns(conn: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    rows.collect()
}

/// The vault of the library as `conn` holds it now (made at `now`).
pub fn build(conn: &Connection, now: i64) -> Result<Vault, VaultError> {
    let mut tables = BTreeMap::new();
    for part in PARTS {
        let names: Vec<String> = if part.columns.is_empty() {
            columns(conn, part.table)?
        } else {
            part.columns.iter().map(|c| (*c).to_owned()).collect()
        };
        let filter = if part.filter.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", part.filter)
        };
        let sql = format!(
            "SELECT {} FROM {}{filter} ORDER BY rowid",
            names.join(", "),
            part.table
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let mut map = BTreeMap::new();
            for (i, name) in names.iter().enumerate() {
                map.insert(name.clone(), cell(row.get_ref(i)?));
            }
            out.push(map);
        }
        tables.insert(part.table.to_owned(), out);
    }
    Ok(Vault {
        format: FORMAT.to_owned(),
        version: VERSION,
        schema: crate::annotations::store::SCHEMA_VERSION,
        made_at: now,
        tables,
    })
}

/// The vault key this library holds, with the SHA-256 of what it uploaded last.
pub type Stored = (AccountKey, Option<[u8; 32]>);

/// The vault key this library holds, with the hash of what it uploaded last.
pub fn stored(conn: &Connection) -> Result<Option<Stored>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT vault_key, uploaded_hash FROM hub_vault WHERE id = 1",
            [],
            |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Option<Vec<u8>>>(1)?)),
        )
        .optional()?
        .and_then(|(key, hash)| {
            let key: [u8; 32] = key.try_into().ok()?;
            Some((AccountKey::new(key), hash.and_then(|h| h.try_into().ok())))
        }))
}

/// Whether the vault on the hub is behind this library (what a round would upload
/// differs from what it uploaded last, or the last upload was refused), with the
/// refusal; `None` when it is current or the library has no code.
pub fn behind(conn: &Connection, now: i64) -> Result<Option<Option<String>>, VaultError> {
    let Some((_, uploaded)) = stored(conn)? else {
        return Ok(None);
    };
    let error: Option<String> = conn
        .query_row("SELECT error FROM hub_vault WHERE id = 1", [], |r| r.get(0))
        .optional()?
        .flatten();
    if uploaded == Some(build(conn, now)?.hash()) && error.is_none() {
        return Ok(None);
    }
    Ok(Some(error))
}

/// When this library made its current code, if it has one.
pub fn made_at(conn: &Connection) -> Result<Option<i64>, StorageError> {
    Ok(conn
        .query_row("SELECT made_at FROM hub_vault WHERE id = 1", [], |r| {
            r.get(0)
        })
        .optional()?)
}

fn set_uploaded(
    conn: &Connection,
    hash: &[u8; 32],
    rev: i64,
    now: i64,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_vault SET uploaded_hash = ?1, rev = ?2, uploaded_at = ?3, error = NULL
         WHERE id = 1",
        params![hash.as_slice(), rev, now],
    )?;
    Ok(())
}

/// Makes a new recovery code for `library` and uploads its vault at once (the old
/// code, if any, opens nothing any more and a restore started with it ends). Returns
/// the code, to be shown once; nothing is kept here if the upload fails.
pub fn make_code(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    now: i64,
) -> Result<RecoveryCode, VaultError> {
    let mut random = [0u8; CODE_RANDOM_LEN];
    getrandom::fill(&mut random)?;
    let code = RecoveryCode::from_random(random);
    let keys = code_keys(&code);
    let vault = build(&userdata.lock(), now)?;
    let sealed = vault.seal(&keys.vault_key)?;
    let rev = client
        .vault_state(&library.token)?
        .vault
        .map_or(0, |v| v.rev);
    let rev = client.put_vault(&library.token, &sealed, rev, Some(&keys.login_key))?;
    userdata.lock().execute(
        "INSERT OR REPLACE INTO hub_vault (id, vault_key, made_at, rev, uploaded_hash, uploaded_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?2)",
        params![
            keys.vault_key.as_bytes().as_slice(),
            now,
            rev,
            vault.hash().as_slice()
        ],
    )?;
    Ok(code)
}

/// What a round's [`sync`] did with the vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synced {
    /// The library has no recovery code yet.
    NoCode,
    /// The hub has no vault of this code any more (another computer made a new code,
    /// or the hub lost it): the code here is forgotten, the page asks for a new one.
    Lost,
    /// The vault on the hub is current.
    Same,
    /// A changed vault was uploaded (its new revision).
    Uploaded(i64),
}

/// A round's look at the vault: reads its state on the hub (with a restore someone
/// started, which the caller shows) and uploads the vault if its contents changed
/// since the last upload. Runs blocking HTTP.
pub fn sync(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    now: i64,
) -> Result<(VaultState, Synced), SyncError> {
    let state = client.vault_state(&library.token)?;
    let Some((key, uploaded)) = stored(&userdata.lock())? else {
        return Ok((state, Synced::NoCode));
    };
    let Some(on_hub) = state.vault else {
        userdata.lock().execute("DELETE FROM hub_vault", [])?;
        tracing::warn!("the hub holds no vault of this library's recovery code; make a new one");
        return Ok((state, Synced::Lost));
    };
    let vault = build(&userdata.lock(), now).map_err(|e| match e {
        VaultError::Storage(e) => SyncError::Storage(e),
        other => SyncError::Storage(StorageError::Random(other.to_string())),
    })?;
    let hash = vault.hash();
    if uploaded == Some(hash) {
        return Ok((state, Synced::Same));
    }
    let sealed = vault
        .seal(&key)
        .map_err(|e| SyncError::Storage(StorageError::Random(e.to_string())))?;
    match client.put_vault(&library.token, &sealed, on_hub.rev, None) {
        Ok(rev) => {
            set_uploaded(&userdata.lock(), &hash, rev, now)?;
            tracing::info!(rev, "the library's vault was uploaded");
            Ok((state, Synced::Uploaded(rev)))
        }
        Err(e) => {
            // A vault that stays behind restores a library without its newer keys or
            // members: the page says so.
            let text = match e.code() {
                Some("too_large") => {
                    "the hub takes no vault this large (its max_vault_bytes)".to_owned()
                }
                _ => e.user_text(),
            };
            tracing::warn!(error = %text, "the library's vault was not uploaded");
            userdata
                .lock()
                .execute("UPDATE hub_vault SET error = ?1 WHERE id = 1", [&text])?;
            Err(e.into())
        }
    }
}

/// A restore of a library that waits for its delay on the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restore {
    /// The hub.
    pub hub_url: String,
    /// The library's handle.
    pub handle: String,
    /// When it was started.
    pub started_at: i64,
    /// When it can be finished.
    pub ready_at: i64,
}

/// The restore that waits, if this library started one.
pub fn pending_restore(conn: &Connection) -> Result<Option<Restore>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT hub_url, handle, started_at, ready_at FROM hub_restore WHERE id = 1",
            [],
            |r| {
                Ok(Restore {
                    hub_url: r.get(0)?,
                    handle: r.get(1)?,
                    started_at: r.get(2)?,
                    ready_at: r.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Notes a restore started on `hub_url` (no secret: the code is asked again).
pub fn note_restore(conn: &Connection, restore: &Restore) -> Result<(), StorageError> {
    conn.execute(
        "INSERT OR REPLACE INTO hub_restore (id, hub_url, handle, started_at, ready_at)
         VALUES (1, ?1, ?2, ?3, ?4)",
        params![
            restore.hub_url,
            restore.handle,
            restore.started_at,
            restore.ready_at
        ],
    )?;
    Ok(())
}

/// What the hub handed out for the restore that waited here, until it is written
/// ([`keep_finished`]).
pub fn finished(conn: &Connection) -> Result<Option<(AccountId, Secret, Vec<u8>)>, StorageError> {
    type Row = (Option<Vec<u8>>, Option<String>, Option<Vec<u8>>);
    let row: Option<Row> = conn
        .query_row(
            "SELECT library, token, vault FROM hub_restore WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some((Some(library), Some(token), Some(vault))) => <[u8; 16]>::try_from(library)
            .ok()
            .map(|id| (AccountId::new(id), Secret::from_text(&token), vault)),
        _ => None,
    })
}

/// Keeps what the hub handed out for the restore that waited here: the new token
/// exists nowhere else.
pub fn keep_finished(
    conn: &Connection,
    library: &AccountId,
    token: &Secret,
    vault: &[u8],
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_restore SET library = ?1, token = ?2, vault = ?3 WHERE id = 1",
        params![library.as_bytes().as_slice(), token.as_str(), vault],
    )?;
    Ok(())
}

/// Why a step of a restore did not go on.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    /// The vault or the database (see [`VaultError`]).
    #[error(transparent)]
    Vault(#[from] VaultError),
    /// The hub refused the step or was not reached.
    #[error("{}", refusal_text(.0))]
    Hub(ClientError),
    /// The hub's version does not work with this library: the text to show.
    #[error("{0}")]
    Version(String),
    /// The hub hands the library out only at this time (Unix seconds).
    #[error("the hub hands the library out only later")]
    Pending(i64),
    /// No restore waits in this library.
    #[error("no restore waits here: start one first")]
    NotWaiting,
    /// The kept hub address does not parse.
    #[error("the kept hub address: {0}")]
    KeptUrl(String),
}

impl From<ClientError> for RestoreError {
    fn from(e: ClientError) -> Self {
        Self::Hub(e)
    }
}

impl From<StorageError> for RestoreError {
    fn from(e: StorageError) -> Self {
        Self::Vault(e.into())
    }
}

/// What a refusal of the hub during a restore means for the person.
pub fn refusal_text(e: &ClientError) -> String {
    match e.code() {
        Some("invalid_login") => {
            "The hub knows no library with this handle and code: check both (the code is \
             the library's, not a person's)."
                .to_owned()
        }
        Some("recovery_not_started") => {
            "The restore is no longer waiting on the hub: the library cancelled it, or it \
             was not finished in time. Start it again."
                .to_owned()
        }
        _ => e.user_text(),
    }
}

/// What starting a restore led to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// The hub hands the library out at this time (Unix seconds); finish it then
    /// ([`finish_restore`]).
    Waiting(i64),
    /// The hub has no delay: the library is restored.
    Restored,
}

/// Starts restoring the library `handle` of `client`'s hub with its `code` into this
/// fresh library (checked first, and the hub's version), notes the restore here and
/// finishes it at once when the hub has no delay.
pub fn start_restore(
    userdata: &UserData,
    client: &HubClient,
    handle: &str,
    code: &RecoveryCode,
    now: i64,
) -> Result<Started, RestoreError> {
    if !is_fresh(&userdata.lock())? {
        return Err(VaultError::NotFresh.into());
    }
    let info = client.info()?;
    if let Some(refusal) = super::version_refusal(&info) {
        return Err(RestoreError::Version(refusal));
    }
    let keys = code_keys(code);
    let ready_at = client.start_library_recovery(handle, &keys.login_key)?;
    note_restore(
        &userdata.lock(),
        &Restore {
            hub_url: client.url().to_string(),
            handle: handle.to_owned(),
            started_at: now,
            ready_at,
        },
    )?;
    tracing::info!(ready_at, "a restore of a library was started");
    if ready_at > now {
        return Ok(Started::Waiting(ready_at));
    }
    finish_restore(userdata, |_| client.clone(), code, now)?;
    Ok(Started::Restored)
}

/// Finishes the restore that waits here with its `code` (typed again: it is never
/// kept): takes the library from the hub (a client of the kept hub address made by
/// `client_for`), keeps the hub's answer until the rows are written, opens the vault
/// and writes it ([`restore`]). A restore the hub no longer knows is forgotten here.
pub fn finish_restore(
    userdata: &UserData,
    client_for: impl FnOnce(&HubUrl) -> HubClient,
    code: &RecoveryCode,
    now: i64,
) -> Result<(), RestoreError> {
    let (pending, kept, fresh) = {
        let conn = userdata.lock();
        (pending_restore(&conn)?, finished(&conn)?, is_fresh(&conn)?)
    };
    let Some(pending) = pending else {
        return Err(RestoreError::NotWaiting);
    };
    if !fresh {
        return Err(VaultError::NotFresh.into());
    }
    let url = HubUrl::parse(&pending.hub_url).map_err(|e| RestoreError::KeptUrl(e.to_string()))?;
    let keys = code_keys(code);
    let (library, token, sealed) = match kept {
        Some(kept) => kept,
        None => match client_for(&url).finish_library_recovery(&pending.handle, &keys.login_key) {
            Ok(done) => {
                keep_finished(&userdata.lock(), &done.library, &done.token, &done.vault)?;
                (done.library, done.token, done.vault)
            }
            Err(e) if e.code() == Some("recovery_pending") => {
                return Err(RestoreError::Pending(pending.ready_at));
            }
            Err(e) => {
                if e.code() == Some("recovery_not_started") {
                    forget_restore(&userdata.lock())?;
                }
                return Err(e.into());
            }
        },
    };
    let opened = Vault::open(&keys.vault_key, &sealed)?;
    restore(
        &userdata.lock(),
        &opened,
        &keys.vault_key,
        &library,
        &url,
        &token,
        now,
    )?;
    tracing::warn!("the library was restored from its recovery code");
    Ok(())
}

/// Forgets the restore that waits here (the hub drops it after a while by itself).
pub fn forget_restore(conn: &Connection) -> Result<(), StorageError> {
    conn.execute("DELETE FROM hub_restore", [])?;
    Ok(())
}

/// Whether `conn` is a fresh library a vault may be restored into: not on a hub, and
/// no profile but the owner's.
pub fn is_fresh(conn: &Connection) -> Result<bool, StorageError> {
    let on_hub: i64 = conn.query_row("SELECT count(*) FROM hub_library", [], |r| r.get(0))?;
    let others: i64 = conn.query_row(
        "SELECT count(*) FROM profiles WHERE id <> ?1",
        [ProfileId::OWNER.0],
        |r| r.get(0),
    )?;
    Ok(on_hub == 0 && others == 0)
}

/// Writes `vault` into the fresh library `conn` with the new `token` from `hub_url`
/// (checked: the vault names the library `library` the hub restored), keeps the
/// code's vault key, marks the owner's personal key missing and forgets the restore
/// that waited. One transaction.
pub fn restore(
    conn: &Connection,
    vault: &Vault,
    vault_key: &AccountKey,
    library: &AccountId,
    hub_url: &HubUrl,
    token: &Secret,
    now: i64,
) -> Result<(), VaultError> {
    match vault.library() {
        Some((id, _)) if id == *library => {}
        _ => return Err(VaultError::OtherLibrary),
    }
    if !is_fresh(conn)? {
        return Err(VaultError::NotFresh);
    }
    let tx = conn.unchecked_transaction()?;
    for part in PARTS {
        let Some(rows) = vault.tables.get(part.table) else {
            continue;
        };
        let here = columns(&tx, part.table)?;
        for row in rows {
            let mut names = Vec::new();
            let mut values = Vec::new();
            for (name, cell) in row {
                if !here.contains(name) {
                    continue;
                }
                let Some(v) = value(cell) else {
                    return Err(VaultError::WrongCode);
                };
                names.push(name.clone());
                values.push(v);
            }
            if part.table == "hub_library" {
                // The vault's hub is the one restored from; the token is the new one.
                for (name, v) in names.iter().zip(values.iter_mut()) {
                    if name == "hub_url" {
                        *v = Value::Text(hub_url.to_string());
                    }
                }
                names.extend(["token".to_owned(), "owner_key_missing".to_owned()]);
                values.extend([Value::Text(token.as_str().to_owned()), Value::Integer(1)]);
                names.push("restored_at".to_owned());
                values.push(Value::Integer(now));
            }
            let is_owner_profile = part.table == "profiles"
                && row.get("id").and_then(serde_json::Value::as_i64) == Some(ProfileId::OWNER.0);
            if is_owner_profile {
                // The owner profile is there already: it takes the vault's name and look.
                let sets: Vec<String> = (names.iter().enumerate())
                    .filter(|(_, n)| *n != "id")
                    .map(|(i, n)| format!("{n} = ?{}", i + 1))
                    .collect();
                let sql = format!(
                    "UPDATE profiles SET {} WHERE id = {}",
                    sets.join(", "),
                    ProfileId::OWNER.0
                );
                tx.execute(&sql, rusqlite::params_from_iter(values.iter()))?;
                continue;
            }
            let holes: Vec<String> = (1..=names.len()).map(|i| format!("?{i}")).collect();
            let sql = format!(
                "INSERT OR REPLACE INTO {} ({}) VALUES ({})",
                part.table,
                names.join(", "),
                holes.join(", ")
            );
            tx.execute(&sql, rusqlite::params_from_iter(values.iter()))?;
        }
    }
    // Uploads that did not finish are sent again on request; removals that did not
    // finish are forgotten (the hub expires what they left).
    tx.execute_batch(
        "UPDATE hub_shelf SET state = 'expired' WHERE state = 'uploading';
         DELETE FROM hub_shelf WHERE state = 'removing';",
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO hub_vault (id, vault_key, made_at, rev, uploaded_hash, uploaded_at)
         VALUES (1, ?1, ?2, 0, ?3, NULL)",
        params![
            vault_key.as_bytes().as_slice(),
            now,
            vault.hash().as_slice()
        ],
    )?;
    tx.execute("DELETE FROM hub_restore", [])?;
    tx.commit()?;
    Ok(())
}

/// Whether the owner's personal key is missing in this restored library.
pub fn owner_key_missing(conn: &Connection) -> Result<bool, StorageError> {
    Ok(conn
        .query_row("SELECT owner_key_missing FROM hub_library", [], |r| {
            r.get::<_, i64>(0)
        })
        .optional()?
        .is_some_and(|m| m == 1))
}

/// Stores `personal` as the owner's personal key of a restored library: the mark of
/// a missing key goes, the owner's account is pulled again from the start, and the
/// owner's records kept sealed meanwhile are dropped (they are opened at the pull).
fn set_owner_key(conn: &Connection, personal: &PersonalKey) -> Result<(), StorageError> {
    let tx = conn.unchecked_transaction()?;
    let owner: Option<Vec<u8>> = tx
        .query_row(
            "SELECT account_id FROM hub_accounts WHERE role = 'owner'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    tx.execute(
        "UPDATE hub_accounts SET personal_key = ?1, personal_key_id = ?2, last_seq = 0
          WHERE role = 'owner'",
        params![personal.key.as_bytes().as_slice(), personal.key_id],
    )?;
    tx.execute("UPDATE hub_library SET owner_key_missing = 0", [])?;
    if let Some(id) = owner.and_then(|b| <[u8; 16]>::try_from(b).ok()) {
        super::backup::forget(&tx, &AccountId::new(id))?;
    }
    tx.commit()?;
    Ok(())
}

/// Why the owner's personal key did not come back.
#[derive(Debug, thiserror::Error)]
pub enum OwnerKeyError {
    /// The hub call failed (a wrong code is its `invalid_login`).
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The user-data database failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The copy opened, but holds another account or no personal key.
    #[error("this code is not the owner's, or holds no notes")]
    NotTheOwner,
    /// The owner's account was not pulled since the restore: the generations of the
    /// owner's notes on the hub are not known yet.
    #[error(
        "the library has not read your account on the hub since the restore yet: wait for \
         its next sync (a few minutes), then try again"
    )]
    NotPulledYet,
    /// No random numbers.
    #[error("no random numbers: {0}")]
    Random(String),
}

impl From<rusqlite::Error> for OwnerKeyError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Storage(e.into())
    }
}

/// Brings the owner's personal key back into a restored library with the owner's own
/// recovery code (a person's code, V3 Phase 43): the hub's copy of the owner account's
/// key slots opens with it; its account key must be this library's for the owner.
/// Runs blocking HTTP.
pub fn bring_back_owner_key(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    code: &RecoveryCode,
) -> Result<u32, OwnerKeyError> {
    let owner = super::store::accounts(&userdata.lock())?
        .into_iter()
        .find(|a| a.role == super::store::Role::Owner)
        .ok_or(OwnerKeyError::NotTheOwner)?;
    let name = owner.name.clone().ok_or(OwnerKeyError::NotTheOwner)?;
    let keys = code.keys();
    let sealed = client.recover_open(&format!("{name}.{}", library.handle), &keys.login_key)?;
    let slots = keys.open(&sealed).map_err(|_| OwnerKeyError::NotTheOwner)?;
    if slots.account() != owner.key.as_bytes() {
        return Err(OwnerKeyError::NotTheOwner);
    }
    let (key_id, key) = slots.newest_personal().ok_or(OwnerKeyError::NotTheOwner)?;
    let personal = PersonalKey {
        key_id,
        key: AccountKey::new(*key),
    };
    set_owner_key(&userdata.lock(), &personal)?;
    Ok(key_id)
}

/// Starts the owner's notes anew in a restored library (the owner has no other
/// device and no code): a new personal key one generation above every generation of
/// the owner's records this library pulled since the restore, so it never repeats
/// one. Refused until a sync of the owner's account succeeded since the restore (a
/// fresh library had none before it): before that the backup holds none of them.
pub fn start_owner_anew(userdata: &UserData) -> Result<u32, OwnerKeyError> {
    let conn = userdata.lock();
    let owner: Option<(Option<Vec<u8>>, Option<i64>)> = conn
        .query_row(
            "SELECT account_id, synced_at FROM hub_accounts WHERE role = 'owner'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((owner, synced_at)) = owner else {
        return Err(OwnerKeyError::NotTheOwner);
    };
    if synced_at.is_none() {
        return Err(OwnerKeyError::NotPulledYet);
    }
    let id = owner
        .and_then(|b| <[u8; 16]>::try_from(b).ok())
        .map(AccountId::new)
        .ok_or(OwnerKeyError::NotTheOwner)?;
    let newest = super::backup::records(&conn, &id)?
        .iter()
        .filter_map(|(_, data)| shelfgauge_core::keys::personal_key_id(data).ok())
        .max()
        .unwrap_or(0);
    let personal = PersonalKey {
        key_id: newest + 1,
        key: AccountKey::generate().map_err(|e| OwnerKeyError::Random(e.to_string()))?,
    };
    set_owner_key(&conn, &personal)?;
    Ok(personal.key_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_client::store;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn url() -> HubUrl {
        HubUrl::parse("https://hub.example.org").unwrap()
    }

    /// A library on its hub with the owner, one member, a key pair, an owner personal
    /// key, a PIN and a Showcase folder.
    fn source() -> UserData {
        let userdata = UserData::open_in_memory().unwrap();
        {
            let conn = userdata.lock();
            store::save_library(
                &conn,
                &url(),
                AccountId::new([7; 16]),
                "smiths",
                &Secret::from_text("old-token"),
                &AccountKey::new([5; 32]),
                ProfileId::OWNER,
                AccountId::new([9; 16]),
                &AccountKey::new([4; 32]),
                "olga",
                100,
            )
            .unwrap();
            conn.execute_batch(
                "UPDATE profiles SET pin_hash = 'secret-pin-hash' WHERE id = 1;
                 INSERT INTO profiles (id, name, role, created_at) VALUES (2, 'Anna', 'reader', 5);
                 INSERT INTO hub_library_keypairs (generation, seal, mail, signing, created_at)
                   VALUES (1, x'11', x'22', x'33', 100);
                 INSERT INTO showcase_folders (kind, path, inner, marked_at)
                   VALUES ('dir', 'Fiction', '', 100);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO hub_accounts (profile_id, role, account_id, account_key, name,
                                           created_at, recovery_code)
                 VALUES (2, 'reader', ?1, ?2, 'anna', 110, 'TRUSTED-CODE')",
                params![[8u8; 16].as_slice(), [6u8; 32].as_slice()],
            )
            .unwrap();
            let fresh = PersonalKey {
                key_id: 1,
                key: AccountKey::new([0x77; 32]),
            };
            store::owner_personal_key(&conn, &fresh).unwrap().unwrap();
        }
        userdata
    }

    #[test]
    fn the_code_keys_are_frozen_and_not_a_persons() {
        let code = RecoveryCode::from_random([0x5a; CODE_RANDOM_LEN]);
        let keys = code_keys(&code);
        let person = code.keys();
        assert_ne!(keys.login_key, person.login_key);
        assert_ne!(keys.vault_key.as_bytes(), &person.wrapping_key);
        assert_ne!(&keys.login_key, keys.vault_key.as_bytes());
        // Frozen (checked with an independent HKDF in Python): a change of the
        // derivation would make every kept code useless.
        assert_eq!(
            hex(&keys.login_key),
            "38ecb353129b9d1237469bdb5feb82255c0522ec773e4a65fd08bbbdaeca5a51"
        );
        assert_eq!(
            hex(keys.vault_key.as_bytes()),
            "78a34ac02baa209cb97ca7a62cb4a6bcfa8c4afc41eca1d3c08111a66801e7ae"
        );
    }

    #[test]
    fn the_vault_carries_no_token_pin_personal_key_or_trusted_code() {
        let userdata = source();
        let vault = build(&userdata.lock(), 200).unwrap();
        let text = serde_json::to_string(&vault).unwrap();
        for secret in ["old-token", "secret-pin-hash", "TRUSTED-CODE"] {
            assert!(!text.contains(secret), "{secret} in the vault");
        }
        assert!(
            !text.contains(&STANDARD.encode([0x77u8; 32])),
            "the owner's personal key"
        );
        assert_eq!(
            vault.library(),
            Some((AccountId::new([7; 16]), "smiths".to_owned()))
        );
        assert_eq!(vault.tables["hub_accounts"].len(), 2);
    }

    #[test]
    fn a_vault_restores_into_a_fresh_library_without_the_owners_key() {
        let userdata = source();
        let vault = build(&userdata.lock(), 200).unwrap();
        let key = AccountKey::new([3; 32]);
        let opened = Vault::open(&key, &vault.seal(&key).unwrap()).unwrap();
        assert!(matches!(
            Vault::open(&AccountKey::new([2; 32]), &vault.seal(&key).unwrap()),
            Err(VaultError::WrongCode)
        ));

        let fresh = UserData::open_in_memory().unwrap();
        let conn = fresh.lock();
        assert!(matches!(
            restore(
                &conn,
                &opened,
                &key,
                &AccountId::new([1; 16]),
                &url(),
                &Secret::from_text("new"),
                300
            ),
            Err(VaultError::OtherLibrary)
        ));
        restore(
            &conn,
            &opened,
            &key,
            &AccountId::new([7; 16]),
            &url(),
            &Secret::from_text("new-token"),
            300,
        )
        .unwrap();
        let library = store::library(&conn).unwrap().unwrap();
        assert_eq!(library.handle, "smiths");
        assert_eq!(library.token.as_str(), "new-token");
        let accounts = store::accounts(&conn).unwrap();
        assert_eq!(accounts.len(), 2);
        let owner = accounts
            .iter()
            .find(|a| a.role == store::Role::Owner)
            .unwrap();
        assert_eq!(owner.key, AccountKey::new([4; 32]));
        assert!(owner.personal.is_none());
        let anna = accounts.iter().find(|a| a.profile == ProfileId(2)).unwrap();
        assert_eq!(anna.key, AccountKey::new([6; 32]));
        let name: String = conn
            .query_row("SELECT name FROM profiles WHERE id = 2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "Anna");
        assert!(owner_key_missing(&conn).unwrap());
        // No personal key is made by itself: it would sit beside the owner's real one.
        let fresh_key = PersonalKey {
            key_id: 1,
            key: AccountKey::new([0x55; 32]),
        };
        assert!(
            store::owner_personal_key(&conn, &fresh_key)
                .unwrap()
                .is_none()
        );
        assert!(
            store::accounts(&conn)
                .unwrap()
                .iter()
                .all(|a| a.personal.is_none())
        );
        // What was restored is what the next round would build: nothing to upload.
        assert_eq!(build(&conn, 400).unwrap().hash(), vault.hash());
        assert_eq!(
            stored(&conn).unwrap().unwrap(),
            (key.clone(), Some(vault.hash()))
        );
        // Not twice.
        assert!(matches!(
            restore(
                &conn,
                &opened,
                &key,
                &AccountId::new([7; 16]),
                &url(),
                &Secret::from_text("x"),
                500
            ),
            Err(VaultError::NotFresh)
        ));
    }

    #[test]
    fn the_owners_notes_start_above_every_generation_seen() {
        let userdata = source();
        let vault = build(&userdata.lock(), 200).unwrap();
        let fresh = UserData::open_in_memory().unwrap();
        {
            let conn = fresh.lock();
            let key = AccountKey::new([3; 32]);
            restore(
                &conn,
                &vault,
                &key,
                &AccountId::new([7; 16]),
                &url(),
                &Secret::from_text("t"),
                300,
            )
            .unwrap();
            let third = PersonalKey {
                key_id: 3,
                key: AccountKey::new([0x31; 32]),
            };
            let (id, data) = third.seal("annotation", "a1", b"{}").unwrap();
            conn.execute(
                "INSERT INTO backup.personal_records (account, id, data, updated_at)
                 VALUES (?1, ?2, ?3, 0)",
                params![[9u8; 16].as_slice(), id, data],
            )
            .unwrap();
        }
        // Not before the owner's account was pulled since the restore.
        assert!(matches!(
            start_owner_anew(&fresh),
            Err(OwnerKeyError::NotPulledYet)
        ));
        store::record_sync(&fresh.lock(), ProfileId::OWNER, Ok(310)).unwrap();
        assert_eq!(start_owner_anew(&fresh).unwrap(), 4);
        let conn = fresh.lock();
        assert!(!owner_key_missing(&conn).unwrap());
        let owner = store::account(&conn, ProfileId::OWNER).unwrap().unwrap();
        assert_eq!(owner.personal.map(|p| p.key_id), Some(4));
        assert_eq!(store::last_seq(&conn, ProfileId::OWNER).unwrap(), 0);
    }
}
