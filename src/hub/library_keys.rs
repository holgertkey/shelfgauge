//! A library's published keys, their signed changes and its card on the hub (V3
//! Phase 48, concept 3.4 and section 4; formats in [`shelfgauge_core::card`]).
//!
//! - The first key set of a library is taken on its token's word (as everything else
//!   it uploads), with a generation above `libraries.key_floor`.
//! - A later set only with a [`KeyChange`] signed by the current signing key (S35: no
//!   unsigned change by the library); the change is kept for readers, the card is
//!   dropped until signed again.
//! - The operator's [`reset`] removes the keys and the card of a library that lost its
//!   keys; its next first set is above every generation it had, and readers see an
//!   unsigned change.
//! - [`lookup`] answers a handle: the library, its keys, its card and the changes
//!   after a generation.
//!
//! A library may use the hub by any of its names, so the hub checks the one inside a
//! change or card only for being well-formed; the reader checks it against the hub it
//! talks to. Other hubs know this one by one name ([`super::network`]) and get no
//! library whose card has another.

use rusqlite::{Connection, OptionalExtension, params};
use shelfgauge_core::card::{
    Card, CardBinding, CardError, Found, KeyChange, KeySet, PublicKey, Signed, SignedJson,
};

use super::{AccountId, HubError};

/// The public id of the library `library` as documents name it.
pub(super) fn public_id(conn: &Connection, library: i64) -> Result<String, HubError> {
    let bytes: Vec<u8> = conn
        .prepare_cached("SELECT public_id FROM libraries WHERE id = ?1")?
        .query_row([library], |r| r.get(0))?;
    let bytes: [u8; 16] = bytes
        .try_into()
        .map_err(|_| HubError::BadRequest("invalid id"))?;
    Ok(AccountId::new(bytes).to_string())
}

fn key(bytes: Vec<u8>) -> rusqlite::Result<PublicKey> {
    bytes.try_into().map(PublicKey).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, "key".into())
    })
}

/// The library's current key set, if it published one.
pub(crate) fn current(conn: &Connection, library: i64) -> Result<Option<KeySet>, HubError> {
    Ok(conn
        .prepare_cached(
            "SELECT generation, seal, mail, signing FROM library_keys WHERE library_id = ?1",
        )?
        .query_row([library], |r| {
            Ok(KeySet {
                generation: r.get(0)?,
                seal: key(r.get(1)?)?,
                mail: key(r.get(2)?)?,
                signing: key(r.get(3)?)?,
            })
        })
        .optional()?)
}

/// The generation a new first set must exceed.
pub(crate) fn floor(conn: &Connection, library: i64) -> Result<u32, HubError> {
    Ok(conn
        .prepare_cached("SELECT key_floor FROM libraries WHERE id = ?1")?
        .query_row([library], |r| r.get(0))?)
}

/// What [`put_keys`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Put {
    /// The set was the current one already.
    Same,
    /// The library's first set (or its first after a reset).
    First,
    /// A signed change to a new set.
    Changed,
}

fn store_keys(conn: &Connection, library: i64, keys: &KeySet, now: i64) -> Result<(), HubError> {
    conn.execute(
        "INSERT INTO library_keys (library_id, generation, seal, mail, signing, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (library_id) DO UPDATE SET generation = excluded.generation,
             seal = excluded.seal, mail = excluded.mail, signing = excluded.signing,
             created_at = excluded.created_at",
        params![
            library,
            keys.generation,
            keys.seal.0.as_slice(),
            keys.mail.0.as_slice(),
            keys.signing.0.as_slice(),
            now
        ],
    )?;
    // The card names the generation that signed it.
    conn.execute("DELETE FROM library_cards WHERE library_id = ?1", [library])?;
    Ok(())
}

/// Publishes `keys` for `library`: the first set as it comes, a later one only with
/// `change` signed by the current set; at most `max_changes` changes (0 = no limit).
pub(crate) fn put_keys(
    conn: &mut Connection,
    library: i64,
    keys: &KeySet,
    change: Option<&Signed>,
    max_changes: u32,
    now: i64,
) -> Result<Put, HubError> {
    let tx = conn.transaction()?;
    let put = match current(&tx, library)? {
        Some(current) if current == *keys => Put::Same,
        None => {
            if keys.generation <= floor(&tx, library)? {
                return Err(HubError::KeyChange(
                    "the first keys after a reset need a higher generation",
                ));
            }
            store_keys(&tx, library, keys, now)?;
            Put::First
        }
        Some(current) => {
            let signed = change.ok_or(HubError::KeyChange(
                "new keys need a change signed by the current ones",
            ))?;
            let read = KeyChange::read(signed).map_err(refused)?;
            let id = public_id(&tx, library)?;
            let binding = shelfgauge_core::card::Binding {
                library: &id,
                hub: &read.hub,
            };
            well_formed_hub(&read.hub)?;
            let opened = KeyChange::open(signed, &current, &binding).map_err(refused)?;
            if opened.keys != *keys {
                return Err(HubError::KeyChange("the change names other keys"));
            }
            let kept: u32 = tx.query_row(
                "SELECT count(*) FROM library_key_changes WHERE library_id = ?1",
                [library],
                |r| r.get(0),
            )?;
            if max_changes != 0 && kept >= max_changes {
                return Err(HubError::Quota("key changes"));
            }
            tx.execute(
                "INSERT INTO library_key_changes
                     (library_id, to_generation, from_generation, data, signature, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    library,
                    keys.generation,
                    current.generation,
                    signed.data,
                    signed.signature.as_slice(),
                    now
                ],
            )?;
            store_keys(&tx, library, keys, now)?;
            Put::Changed
        }
    };
    tx.commit()?;
    Ok(put)
}

/// A refused key change.
fn refused(error: CardError) -> HubError {
    HubError::KeyChange(match error {
        CardError::Format => "the change is not readable",
        CardError::Signature => "the change is not signed by the current keys",
        CardError::Binding => "the change names another library",
        CardError::Chain => "the change does not follow the current keys",
        CardError::Policy(_) => "the change is refused",
    })
}

/// Refuses a hub name that is not one ([`shelfgauge_core::address::normalize_hub`]
/// in its normalized form).
fn well_formed_hub(hub: &str) -> Result<(), HubError> {
    match shelfgauge_core::address::normalize_hub(hub) {
        Some(normal) if normal == hub => Ok(()),
        _ => Err(HubError::InvalidCard("the hub's name is not one")),
    }
}

/// Publishes the signed card of `library`: signed by its current keys, naming it and
/// its handle, within the hub's policy and `max_bytes`.
pub(crate) fn put_card(
    conn: &Connection,
    library: i64,
    signed: &Signed,
    max_bytes: usize,
    now: i64,
) -> Result<(), HubError> {
    if signed.data.len() > max_bytes {
        return Err(HubError::TooLarge);
    }
    let keys = current(conn, library)?.ok_or(HubError::KeyChange(
        "publish the library's keys before its card",
    ))?;
    let read = Card::read(signed).map_err(|_| HubError::InvalidCard("the card is not readable"))?;
    well_formed_hub(&read.hub)?;
    let id = public_id(conn, library)?;
    let handle: String = conn.query_row(
        "SELECT handle FROM libraries WHERE id = ?1",
        [library],
        |r| r.get(0),
    )?;
    let binding = CardBinding {
        library: &id,
        hub: &read.hub,
        handle: &handle,
    };
    let card = Card::open(signed, &keys, &binding).map_err(|e| {
        HubError::InvalidCard(match e {
            CardError::Signature => "the card is not signed by the library's current keys",
            CardError::Binding => "the card names another library, handle or key generation",
            _ => "the card is not readable",
        })
    })?;
    card.check_policy().map_err(|e| match e {
        CardError::Policy(why) => HubError::InvalidCard(why),
        _ => HubError::InvalidCard("the card is refused"),
    })?;
    conn.execute(
        "INSERT INTO library_cards (library_id, data, signature, updated_at, mode)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (library_id) DO UPDATE SET data = excluded.data,
             signature = excluded.signature, updated_at = excluded.updated_at,
             mode = excluded.mode",
        params![
            library,
            signed.data,
            signed.signature.as_slice(),
            now,
            card.mode
        ],
    )?;
    Ok(())
}

/// The signed card of `library`, if it has one.
pub(crate) fn card(conn: &Connection, library: i64) -> Result<Option<Signed>, HubError> {
    let row: Option<(Vec<u8>, Vec<u8>)> = conn
        .prepare_cached("SELECT data, signature FROM library_cards WHERE library_id = ?1")?
        .query_row([library], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    Ok(row.and_then(|(data, signature)| {
        Some(Signed {
            data,
            signature: signature.try_into().ok()?,
        })
    }))
}

/// How many active libraries have a card that names another host than `own`: closed to
/// other hubs ([`super::network`]).
pub(crate) fn cards_elsewhere(conn: &Connection, own: &str) -> Result<usize, HubError> {
    let mut stmt = conn.prepare(
        "SELECT c.data, c.signature FROM library_cards c
         JOIN libraries l ON l.id = c.library_id WHERE l.state = 'active'",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    let mut count = 0;
    for row in rows {
        let (data, signature) = row?;
        let Ok(signature) = signature.try_into() else {
            continue;
        };
        if Card::read(&Signed { data, signature }).is_ok_and(|card| card.hub != own) {
            count += 1;
        }
    }
    Ok(count)
}

/// A library found by [`lookup`]: its internal id and the answer.
#[derive(Debug)]
pub(crate) struct Looked {
    /// The internal id (logged, never the handle).
    pub library: i64,
    /// The answer.
    pub found: Found,
}

/// The active library with `handle`, with its keys, card and the key changes to
/// generations above `since` (none without `since`). A suspended library is not
/// found (*strict*: the hub serves no card of a library its operator stopped).
pub(crate) fn lookup(
    conn: &Connection,
    handle: &str,
    since: Option<u32>,
) -> Result<Option<Looked>, HubError> {
    let row: Option<(i64, Vec<u8>, String)> = conn
        .prepare_cached(
            "SELECT id, public_id, handle FROM libraries WHERE handle = ?1 AND state = 'active'",
        )?
        .query_row([handle], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((library, public, handle)) = row else {
        return Ok(None);
    };
    let public: [u8; 16] = public
        .try_into()
        .map_err(|_| HubError::BadRequest("invalid id"))?;
    let keys = current(conn, library)?;
    let card = card(conn, library)?.map(|c| SignedJson::from(&c));
    let changes = match since {
        None => Vec::new(),
        Some(since) => {
            let mut stmt = conn.prepare_cached(
                "SELECT data, signature FROM library_key_changes
                 WHERE library_id = ?1 AND to_generation > ?2 ORDER BY to_generation",
            )?;
            let rows = stmt.query_map(params![library, since], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (data, signature) = row?;
                if let Ok(signature) = signature.try_into() {
                    out.push(SignedJson::from(&Signed { data, signature }));
                }
            }
            out
        }
    };
    Ok(Some(Looked {
        library,
        found: Found {
            library: AccountId::new(public).to_string(),
            handle,
            keys,
            card,
            changes,
        },
    }))
}

/// The operator's reset of a library's keys (it lost them): its keys and card go, the
/// changes stay, and its next first set must exceed every generation it had. `None`:
/// no such library; `Some(false)`: it has no keys.
pub(crate) fn reset(conn: &mut Connection, library: i64) -> Result<Option<bool>, HubError> {
    let tx = conn.transaction()?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM libraries WHERE id = ?1)",
        [library],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let Some(keys) = current(&tx, library)? else {
        return Ok(Some(false));
    };
    let highest: u32 = tx.query_row(
        "SELECT max(?2, coalesce(max(to_generation), 0)) FROM library_key_changes
         WHERE library_id = ?1",
        params![library, keys.generation],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE libraries SET key_floor = max(key_floor, ?2) WHERE id = ?1",
        params![library, highest],
    )?;
    tx.execute("DELETE FROM library_keys WHERE library_id = ?1", [library])?;
    tx.execute("DELETE FROM library_cards WHERE library_id = ?1", [library])?;
    tx.commit()?;
    Ok(Some(true))
}
