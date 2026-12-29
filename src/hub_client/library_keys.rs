//! The library's key pairs and its card on the hub (V3 Phase 48, concept 3.4 and
//! section 4; formats in [`shelfgauge_core::card`], the hub's side in
//! `src/hub/library_keys.rs`).
//!
//! - Three key pairs per generation (seal, mail, signing; S33), their seeds kept in
//!   `hub_library_keypairs` of `userdata.sqlite` like the token.
//! - [`publish`] runs with the library's round: it makes the first generation (above
//!   the hub's floor), publishes the current set (a later one with a change signed by
//!   the set the hub has, S35) and the card when its text, the keys or the handle
//!   changed. When the hub holds a set this library does not have, it publishes
//!   nothing and marks `keys_differ`: the hub's operator must reset the keys.
//! - [`change_keys`] (Settings → Hub, **Change library keys**) makes a new generation
//!   and retires the current one; the next [`publish`] announces it, signed.
//! - A retired generation is kept as long as the hub keeps an access request
//!   (`[lending] access_request_days`, [`RETIRED_KEEP_DAYS`] from a hub without it), so
//!   requests sealed to it still open, then forgotten; never in a round in which the
//!   hub does not say how long.
//!
//! Never logged: the seeds, the handle, the card's text.

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use shelfgauge_core::card::{Binding, Card, KeyChange, KeySet};
use shelfgauge_core::crypto::{MailKey, SEED_LEN, SealKey, SigningKey};

use super::HubClient;
use super::store::HubLibrary;
use super::sync::SyncError;
use crate::annotations::store::UserData;
use crate::storage::StorageError;

/// How long a retired generation's private keys are kept (days) when the hub answers
/// without an `access_request_days` (older than V3 Phase 49): requests sealed to it
/// before the change still open.
pub const RETIRED_KEEP_DAYS: u32 = 30;

/// One generation of the library's key pairs. `Debug` shows no key.
pub struct KeyPairs {
    /// The generation.
    pub generation: u32,
    /// The seal key (requests sealed to the library).
    pub seal: SealKey,
    /// The mail key (its replies and automatic letters).
    pub mail: MailKey,
    /// The signing key (the card and the next key change).
    pub signing: SigningKey,
}

impl std::fmt::Debug for KeyPairs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPairs")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl KeyPairs {
    /// The public set.
    pub fn public(&self) -> KeySet {
        KeySet::of(self.generation, &self.seal, &self.mail, &self.signing)
    }
}

fn seed(bytes: Vec<u8>) -> rusqlite::Result<[u8; SEED_LEN]> {
    bytes.try_into().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, "seed".into())
    })
}

fn pairs_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<KeyPairs> {
    Ok(KeyPairs {
        generation: row.get(0)?,
        seal: SealKey::from_seed(seed(row.get(1)?)?),
        mail: MailKey::from_seed(seed(row.get(2)?)?),
        signing: SigningKey::from_seed(seed(row.get(3)?)?),
    })
}

/// The current (newest, not retired) generation, if any.
pub fn current(conn: &Connection) -> Result<Option<KeyPairs>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT generation, seal, mail, signing FROM hub_library_keypairs
             WHERE retired_at IS NULL ORDER BY generation DESC LIMIT 1",
            [],
            pairs_of,
        )
        .optional()?)
}

/// The generation `generation`, retired or not.
pub fn by_generation(conn: &Connection, generation: u32) -> Result<Option<KeyPairs>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT generation, seal, mail, signing FROM hub_library_keypairs
             WHERE generation = ?1",
            [generation],
            pairs_of,
        )
        .optional()?)
}

fn random_seed() -> Result<[u8; SEED_LEN], StorageError> {
    let mut seed = [0u8; SEED_LEN];
    getrandom::fill(&mut seed).map_err(|e| StorageError::Random(e.to_string()))?;
    Ok(seed)
}

/// Makes generation `generation` from fresh seeds and retires every other.
fn create(conn: &Connection, generation: u32, now: i64) -> Result<KeyPairs, StorageError> {
    let (seal, mail, signing) = (random_seed()?, random_seed()?, random_seed()?);
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE hub_library_keypairs SET retired_at = ?1 WHERE retired_at IS NULL",
        [now],
    )?;
    tx.execute(
        "INSERT INTO hub_library_keypairs (generation, seal, mail, signing, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            generation,
            seal.as_slice(),
            mail.as_slice(),
            signing.as_slice(),
            now
        ],
    )?;
    tx.commit()?;
    Ok(KeyPairs {
        generation,
        seal: SealKey::from_seed(seal),
        mail: MailKey::from_seed(mail),
        signing: SigningKey::from_seed(signing),
    })
}

/// The highest generation this library ever made (0: none).
fn highest(conn: &Connection) -> Result<u32, StorageError> {
    Ok(conn.query_row(
        "SELECT coalesce(max(generation), 0) FROM hub_library_keypairs",
        [],
        |r| r.get(0),
    )?)
}

/// **Change library keys**: a new generation; the current one is retired (kept as
/// long as a request may wait on the hub). The next [`publish`] announces it, signed by the set the
/// hub has. Returns the new generation.
pub fn change_keys(conn: &Connection, now: i64) -> Result<u32, StorageError> {
    let generation = highest(conn)? + 1;
    create(conn, generation, now)?;
    Ok(generation)
}

/// Forgets retired generations older than `keep_days`, never `served`: the
/// generation the hub still publishes (its signing key signs the change to the
/// current one, and requests are sealed to it until then).
fn forget_retired(
    conn: &Connection,
    now: i64,
    keep_days: i64,
    served: Option<u32>,
) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM hub_library_keypairs
         WHERE retired_at IS NOT NULL AND retired_at < ?1 AND generation IS NOT ?2",
        params![now - keep_days * 86_400, served],
    )?;
    Ok(())
}

/// Counts the keeping of `generation` from `now`: the hub stopped publishing it.
fn retired_now(conn: &Connection, generation: u32, now: i64) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE hub_library_keypairs SET retired_at = ?2
         WHERE generation = ?1 AND retired_at IS NOT NULL",
        params![generation, now],
    )?;
    Ok(())
}

/// The card's text as the library's admin wrote it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardText {
    /// The display name (empty: the library's name).
    pub name: String,
    /// A short description.
    pub description: String,
    /// Languages (BCP 47 tags).
    pub languages: Vec<String>,
    /// Whether the library takes requests for its catalog (`on_request`, V3 Phase 50)
    /// or answers only its own accounts (`closed`, the default); set on its own
    /// ([`set_card_mode`]), not by [`set_card_text`].
    pub on_request: bool,
}

/// The card's text (empty when never written).
pub fn card_text(conn: &Connection) -> Result<CardText, StorageError> {
    let row: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT name, description, languages, mode FROM hub_card WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    Ok(
        row.map_or_else(CardText::default, |(name, description, languages, mode)| {
            CardText {
                on_request: mode == shelfgauge_core::card::ON_REQUEST,
                name,
                description,
                languages: languages
                    .split(',')
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned)
                    .collect(),
            }
        }),
    )
}

/// Why a card's text is refused (shown to the admin).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CardTextError(pub &'static str);

impl CardText {
    /// The text as given in a form: trimmed, languages split at commas or spaces;
    /// refused when it breaks the card's limits.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge::hub_client::library_keys::CardText;
    ///
    /// let text = CardText::from_form(" Smiths ", "Old books", "en, pt-BR").unwrap();
    /// assert_eq!(text.languages, ["en", "pt-BR"]);
    /// assert!(CardText::from_form("", "", "en_US").is_err());
    /// ```
    pub fn from_form(
        name: &str,
        description: &str,
        languages: &str,
    ) -> Result<Self, CardTextError> {
        use shelfgauge_core::card as core;
        let text = Self {
            on_request: false,
            name: name.trim().to_owned(),
            description: description.trim().replace("\r\n", "\n"),
            languages: languages
                .split([',', ' '])
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
        };
        if text.name.chars().count() > core::MAX_NAME_CHARS {
            return Err(CardTextError("The name is too long."));
        }
        if text.description.chars().count() > core::MAX_DESCRIPTION_CHARS {
            return Err(CardTextError("The description is too long."));
        }
        if text.languages.len() > core::MAX_LANGUAGES {
            return Err(CardTextError("Name at most 8 languages."));
        }
        if !text.languages.iter().all(|l| core::language_tag(l)) {
            return Err(CardTextError(
                "Name languages by their codes, such as en, ru or pt-BR.",
            ));
        }
        Ok(text)
    }
}

/// Stores the card's text; it is published at the library's next round.
pub fn set_card_text(conn: &Connection, text: &CardText) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO hub_card (id, name, description, languages) VALUES (1, ?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET name = excluded.name,
             description = excluded.description, languages = excluded.languages",
        params![text.name, text.description, text.languages.join(",")],
    )?;
    Ok(())
}

/// Sets whether the library takes requests for its catalog (V3 Phase 50); the card
/// is published again at the library's next round. It ends the Automatic mode
/// ([`super::access::set_automatic`]).
pub fn set_card_mode(conn: &Connection, on_request: bool) -> Result<(), StorageError> {
    let mode = if on_request {
        shelfgauge_core::card::ON_REQUEST
    } else {
        shelfgauge_core::card::CLOSED
    };
    conn.execute(
        "INSERT INTO hub_card (id, mode) VALUES (1, ?1)
         ON CONFLICT (id) DO UPDATE SET mode = excluded.mode, automatic_since = NULL",
        [mode],
    )?;
    Ok(())
}

fn published_hash(conn: &Connection) -> Result<Option<Vec<u8>>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT published_hash FROM hub_card WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

fn set_published_hash(conn: &Connection, hash: &[u8]) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO hub_card (id, published_hash) VALUES (1, ?1)
         ON CONFLICT (id) DO UPDATE SET published_hash = excluded.published_hash",
        [hash],
    )?;
    Ok(())
}

/// Whether the hub holds other keys of this library than it has.
pub fn keys_differ(conn: &Connection) -> Result<bool, StorageError> {
    Ok(conn
        .query_row("SELECT keys_differ FROM hub_library", [], |r| r.get(0))
        .optional()?
        .unwrap_or(false))
}

fn set_keys_differ(conn: &Connection, differ: bool) -> Result<(), StorageError> {
    conn.execute("UPDATE hub_library SET keys_differ = ?1", [differ])?;
    Ok(())
}

/// The card the library publishes: its text (the name defaulting to `library_name`)
/// bound to the library, its hub, its handle and the key generation.
fn card(
    library: &HubLibrary,
    text: &CardText,
    library_name: &str,
    generation: u32,
    at: i64,
) -> Card {
    let name = if text.name.is_empty() {
        library_name
            .trim()
            .chars()
            .take(shelfgauge_core::card::MAX_NAME_CHARS)
            .collect()
    } else {
        text.name.clone()
    };
    Card {
        at,
        generation,
        handle: library.handle.clone(),
        hub: library.hub_url.address_host().to_owned(),
        library: library.library_id.to_string(),
        mode: if text.on_request {
            shelfgauge_core::card::ON_REQUEST
        } else {
            shelfgauge_core::card::CLOSED
        }
        .into(),
        name,
        description: text.description.clone(),
        languages: text.languages.clone(),
        ..Card::default()
    }
}

/// The hash of a card without its time: a card is published again only when this
/// changes (or the hub lost it).
fn card_hash(card: &Card) -> Vec<u8> {
    let without_time = Card {
        at: 0,
        ..card.clone()
    };
    let json = serde_json::to_vec(&without_time).expect("cards serialize");
    Sha256::digest(json).to_vec()
}

/// What [`publish`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Published {
    /// The hub had the keys and the card already.
    UpToDate,
    /// The keys or the card were published.
    Published,
    /// The hub holds keys this library does not have: nothing was published.
    KeysDiffer,
}

/// Publishes the library's keys and card on its hub as needed (see the module).
/// Runs blocking HTTP; the database is locked only between the calls.
/// `keep_days` is the hub's `access_request_days`: how long a retired generation is
/// kept (`None`: the hub did not say; none is forgotten).
pub fn publish(
    userdata: &UserData,
    client: &HubClient,
    library: &HubLibrary,
    library_name: &str,
    keep_days: Option<u32>,
    now: i64,
) -> Result<Published, SyncError> {
    let hub = client.library_keys(&library.token)?;
    let mut keys_put = false;
    let local = {
        let conn = userdata.lock();
        let served = hub.keys.as_ref().map(|k| k.generation);
        if let Some(days) = keep_days {
            forget_retired(&conn, now, i64::from(days), served)?;
        }
        match (current(&conn)?, &hub.keys) {
            // The hub has keys, this library none: lost (or an old backup).
            (None, Some(_)) => {
                set_keys_differ(&conn, true)?;
                return Ok(Published::KeysDiffer);
            }
            (None, None) => create(&conn, (highest(&conn)? + 1).max(hub.floor + 1), now)?,
            // Keys from before the operator's reset: a new generation above the floor.
            (Some(local), None) if local.generation <= hub.floor => {
                create(&conn, (highest(&conn)? + 1).max(hub.floor + 1), now)?
            }
            (Some(local), _) => local,
        }
    };
    let set = local.public();
    match &hub.keys {
        Some(theirs) if *theirs == set => {}
        None => {
            client.put_library_keys(&library.token, &set, None)?;
            keys_put = true;
        }
        Some(theirs) => {
            // A change made here: signed by the set the hub has, if this library
            // still holds it.
            let old = by_generation(&userdata.lock(), theirs.generation)?;
            let Some(old) = old.filter(|old| old.public() == *theirs) else {
                set_keys_differ(&userdata.lock(), true)?;
                return Ok(Published::KeysDiffer);
            };
            let id = library.library_id.to_string();
            let binding = Binding {
                library: &id,
                hub: library.hub_url.address_host(),
            };
            let change = KeyChange::sign(&old.signing, theirs, &set, &binding, now);
            client.put_library_keys(&library.token, &set, Some(&change))?;
            // Requests sealed to it may still come: kept from now on.
            retired_now(&userdata.lock(), theirs.generation, now)?;
            keys_put = true;
        }
    }
    let (text, published) = {
        let conn = userdata.lock();
        set_keys_differ(&conn, false)?;
        (card_text(&conn)?, published_hash(&conn)?)
    };
    let card = card(library, &text, library_name, local.generation, now);
    let hash = card_hash(&card);
    if keys_put || !hub.card || published.as_deref() != Some(hash.as_slice()) {
        client.put_library_card(&library.token, &card.sign(&local.signing))?;
        set_published_hash(&userdata.lock(), &hash)?;
        tracing::info!(
            generation = local.generation,
            keys = keys_put,
            "library card published"
        );
        return Ok(Published::Published);
    }
    Ok(if keys_put {
        Published::Published
    } else {
        Published::UpToDate
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn userdata() -> UserData {
        UserData::open_in_memory().unwrap()
    }

    #[test]
    fn generations_rise_and_retired_ones_are_kept_a_while() {
        let data = userdata();
        let conn = data.lock();
        assert!(current(&conn).unwrap().is_none());
        assert_eq!(change_keys(&conn, 100).unwrap(), 1);
        let first = current(&conn).unwrap().unwrap().public();
        assert_eq!(change_keys(&conn, 200).unwrap(), 2);
        let now = current(&conn).unwrap().unwrap();
        assert_eq!(now.generation, 2);
        assert_ne!(now.public().seal, first.seal);
        assert_eq!(by_generation(&conn, 1).unwrap().unwrap().public(), first);
        // The hub's `access_request_days`, here 10.
        const KEEP: i64 = 10;
        let later = 200 + KEEP * 86_400;
        forget_retired(&conn, later - 1, KEEP, None).unwrap();
        assert!(by_generation(&conn, 1).unwrap().is_some());
        // The generation the hub still publishes is never forgotten.
        forget_retired(&conn, later + 1, KEEP, Some(1)).unwrap();
        assert!(by_generation(&conn, 1).unwrap().is_some());
        retired_now(&conn, 1, later + 1).unwrap();
        forget_retired(&conn, later + 2, KEEP, None).unwrap();
        assert!(
            by_generation(&conn, 1).unwrap().is_some(),
            "counted from the change"
        );
        forget_retired(&conn, later + 2 + KEEP * 86_400, KEEP, None).unwrap();
        assert!(by_generation(&conn, 1).unwrap().is_none());
        assert!(
            by_generation(&conn, 2).unwrap().is_some(),
            "the current one stays"
        );
        assert!(!format!("{now:?}").contains("seal:"));
    }

    #[test]
    fn the_card_text_round_trips_and_is_checked() {
        let data = userdata();
        let conn = data.lock();
        assert_eq!(card_text(&conn).unwrap(), CardText::default());
        let text = CardText::from_form("Smiths", "Old\r\nbooks", "en ru").unwrap();
        set_card_text(&conn, &text).unwrap();
        assert_eq!(card_text(&conn).unwrap(), text);
        assert_eq!(text.description, "Old\nbooks");
        assert!(CardText::from_form(&"x".repeat(65), "", "").is_err());
        assert!(CardText::from_form("", &"x".repeat(501), "").is_err());
        assert!(CardText::from_form("", "", "en ru de fr es it pt nl sv").is_err());
    }
}
