//! The sealed formats of the hub's accounts, shared by the library and the hub's
//! reader app: sync records under an account key, personal records under a
//! generation of the personal key, and the key slots of a bundle or a pairing.
//!
//! Every construction is AES-256-GCM with a 12-byte nonce and HMAC-SHA256; the caller
//! supplies keys and nonces (this crate takes no randomness, so it builds for
//! `wasm32-unknown-unknown`), and a nonce must never be used twice with one key. The
//! reader app does the same with WebCrypto; the interop vectors are in
//! `tests/fixtures/publication/records.json` and `personal.json` of the `shelfgauge`
//! repository.
//!
//! - **A record** (version 1): `[1 u16 BE][nonce 12][ciphertext + tag]`, the associated
//!   data `"sg-record"` ‖ version ‖ kind ‖ 0 ‖ id ([`record_associated_data`]), so the
//!   hub cannot move a ciphertext to another record.
//! - **A personal record** (version 2, kind [`PERSONAL_KIND`]):
//!   `[2 u16 BE][key_id u32 BE][nonce 12][ciphertext + tag]`, the associated data
//!   `"sg-record"` ‖ 2 ‖ `"p"` ‖ 0 ‖ id ‖ 0 ‖ key_id; the plaintext is
//!   [`pad`]ded `inner kind ‖ 0 ‖ inner id ‖ 0 ‖ record JSON`, and the record's id on
//!   the hub is [`personal_id`] of the inner kind and id, so neither the hub nor the
//!   library learns the kind, the book, or a size finer than the padding buckets.
//! - **Key slots** ([`KeySlots`]): the plaintext of a bundle (kind [`BUNDLE_KIND`],
//!   sealed under a password's wrapping key) and of a pairing payload (kind
//!   [`PAIRING_KIND`], under the link's one-time key): `[2][count u8]` then per slot
//!   `[slot kind u8][key_id u32 BE][key 32]`.

use std::fmt;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::publication::{NONCE_LEN, TAG_LEN, pad, unpad};

/// The length of every key here.
pub const KEY_LEN: usize = 32;

/// The version of a record under an account key (and of its associated data).
pub const RECORD_VERSION: u16 = 1;

/// The version of a personal record.
pub const PERSONAL_VERSION: u16 = 2;

/// The hub's kind of every personal record.
pub const PERSONAL_KIND: &str = "p";

/// The kind under which the key slots are sealed under a password's wrapping key (the
/// bundle; empty id).
pub const BUNDLE_KIND: &str = "bundle";

/// The kind under which the key slots are sealed under a pairing link's one-time key
/// (empty id).
pub const PAIRING_KIND: &str = "pairing";

/// The version byte of [`KeySlots`].
pub const SLOTS_VERSION: u8 = 2;

/// The most slots in a [`KeySlots`].
pub const MAX_SLOTS: usize = 64;

/// The length of one slot: kind, `key_id`, key.
const SLOT_LEN: usize = 5 + KEY_LEN;

/// The slot kind of the account key (one per list, `key_id` 0).
pub const ACCOUNT_SLOT: u8 = 1;

/// The slot kind of a generation of the personal key (`key_id` the generation, from 1).
pub const PERSONAL_SLOT: u8 = 2;

/// Why a record or a slot list could not be opened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// Shorter than its header and tag.
    #[error("the record is truncated")]
    Truncated,
    /// A record version this build does not know here.
    #[error("unsupported record version {0}")]
    UnsupportedVersion(u16),
    /// Another key, kind or id, or altered data.
    #[error("the record does not decrypt with this key at this place")]
    Decrypt,
    /// It decrypted, but its content is not what the format says.
    #[error("the record's content is malformed")]
    Malformed,
}

fn cipher(key: &[u8; KEY_LEN]) -> Aes256Gcm {
    Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key))
}

fn seal(key: &[u8; KEY_LEN], nonce: [u8; NONCE_LEN], ad: &[u8], plain: &[u8]) -> Vec<u8> {
    cipher(key)
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: plain,
                aad: ad,
            },
        )
        .expect("AES-GCM encrypts any record below 64 GiB")
}

fn unseal(
    key: &[u8; KEY_LEN],
    nonce: &[u8],
    ad: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, RecordError> {
    let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| RecordError::Truncated)?;
    cipher(key)
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: sealed,
                aad: ad,
            },
        )
        .map_err(|_| RecordError::Decrypt)
}

/// The base64url (no padding) HMAC-SHA256 under `key` of `label` ‖ `data`: the record
/// ids derived under a key.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::keys::mac_id;
///
/// let id = mac_id(&[3; 32], b"position", b"content");
/// assert_eq!(id.len(), 43);
/// assert_ne!(id, mac_id(&[4; 32], b"position", b"content"));
/// ```
pub fn mac_id(key: &[u8; KEY_LEN], label: &[u8], data: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key)
        .expect("HMAC takes keys of any length");
    mac.update(label);
    mac.update(data);
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// The associated data of a record: `"sg-record"`, the version (u16 BE), the kind, a
/// zero byte and the record id.
pub fn record_associated_data(version: u16, kind: &str, id: &str) -> Vec<u8> {
    let mut ad = Vec::with_capacity(9 + 2 + kind.len() + 1 + id.len());
    ad.extend_from_slice(b"sg-record");
    ad.extend_from_slice(&version.to_be_bytes());
    ad.extend_from_slice(kind.as_bytes());
    ad.push(0);
    ad.extend_from_slice(id.as_bytes());
    ad
}

/// Seals the plaintext of record `id` of `kind` under `key` with `nonce` (version 1).
pub fn encrypt_record(
    key: &[u8; KEY_LEN],
    kind: &str,
    id: &str,
    plain: &[u8],
    nonce: [u8; NONCE_LEN],
) -> Vec<u8> {
    let ad = record_associated_data(RECORD_VERSION, kind, id);
    let ciphertext = seal(key, nonce, &ad, plain);
    let mut out = Vec::with_capacity(2 + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&RECORD_VERSION.to_be_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    out
}

/// Opens record `id` of `kind` (version 1).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::keys::{encrypt_record, open_record};
///
/// let sealed = encrypt_record(&[7; 32], "annotation", "a1", b"{}", [1; 12]);
/// assert_eq!(open_record(&[7; 32], "annotation", "a1", &sealed).unwrap(), b"{}");
/// assert!(open_record(&[7; 32], "annotation", "a2", &sealed).is_err());
/// ```
pub fn open_record(
    key: &[u8; KEY_LEN],
    kind: &str,
    id: &str,
    data: &[u8],
) -> Result<Vec<u8>, RecordError> {
    if data.len() < 2 + NONCE_LEN + TAG_LEN {
        return Err(RecordError::Truncated);
    }
    let version = u16::from_be_bytes([data[0], data[1]]);
    if version != RECORD_VERSION {
        return Err(RecordError::UnsupportedVersion(version));
    }
    let ad = record_associated_data(version, kind, id);
    unseal(key, &data[2..2 + NONCE_LEN], &ad, &data[2 + NONCE_LEN..])
}

/// The hub id of the personal record with `inner_kind` and `inner_id` under a
/// generation of the personal key: [`mac_id`] of `"p"` ‖ kind ‖ 0 ‖ id. Deterministic
/// per generation, so one book keeps one position record.
pub fn personal_id(personal: &[u8; KEY_LEN], inner_kind: &str, inner_id: &str) -> String {
    let mut data = Vec::with_capacity(inner_kind.len() + 1 + inner_id.len());
    data.extend_from_slice(inner_kind.as_bytes());
    data.push(0);
    data.extend_from_slice(inner_id.as_bytes());
    mac_id(personal, PERSONAL_KIND.as_bytes(), &data)
}

/// The associated data of personal record `id` sealed under generation `key_id`:
/// [`record_associated_data`] of version 2, kind `"p"` and `id`, then a zero byte and
/// the generation (u32 BE).
pub fn personal_associated_data(id: &str, key_id: u32) -> Vec<u8> {
    let mut ad = record_associated_data(PERSONAL_VERSION, PERSONAL_KIND, id);
    ad.push(0);
    ad.extend_from_slice(&key_id.to_be_bytes());
    ad
}

/// The opened content of a personal record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Personal {
    /// The inner kind (`annotation`, `position`, `shelf_item`, later more).
    pub kind: String,
    /// The inner id (an annotation's id, a book's content key in base64url).
    pub id: String,
    /// The record's JSON.
    pub plain: Vec<u8>,
}

fn valid_inner(text: &str) -> bool {
    !text.is_empty() && !text.as_bytes().contains(&0)
}

/// The generation a personal record is sealed under, read from its header without a
/// key.
pub fn personal_key_id(data: &[u8]) -> Result<u32, RecordError> {
    let [a, b, ..] = data else {
        return Err(RecordError::Truncated);
    };
    let version = u16::from_be_bytes([*a, *b]);
    if version != PERSONAL_VERSION {
        return Err(RecordError::UnsupportedVersion(version));
    }
    if data.len() < 6 + NONCE_LEN + TAG_LEN {
        return Err(RecordError::Truncated);
    }
    Ok(u32::from_be_bytes([data[2], data[3], data[4], data[5]]))
}

/// Seals a personal record under generation `key_id` with `nonce`: its hub id and its
/// sealed bytes.
///
/// # Panics
///
/// If the inner kind or id is empty or holds a zero byte.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::keys::{Personal, encrypt_personal, open_personal, personal_key_id};
///
/// let record = Personal { kind: "position".into(), id: "AAEC".into(), plain: b"{}".to_vec() };
/// let (id, sealed) = encrypt_personal(&[5; 32], 1, &record, [2; 12]);
/// assert_eq!(personal_key_id(&sealed).unwrap(), 1);
/// assert_eq!(open_personal(&[5; 32], &id, &sealed).unwrap(), record);
/// ```
pub fn encrypt_personal(
    personal: &[u8; KEY_LEN],
    key_id: u32,
    record: &Personal,
    nonce: [u8; NONCE_LEN],
) -> (String, Vec<u8>) {
    assert!(
        valid_inner(&record.kind) && valid_inner(&record.id),
        "a personal record needs an inner kind and id without zero bytes"
    );
    let id = personal_id(personal, &record.kind, &record.id);
    let mut inner =
        Vec::with_capacity(record.kind.len() + record.id.len() + 2 + record.plain.len());
    inner.extend_from_slice(record.kind.as_bytes());
    inner.push(0);
    inner.extend_from_slice(record.id.as_bytes());
    inner.push(0);
    inner.extend_from_slice(&record.plain);
    let ciphertext = seal(
        personal,
        nonce,
        &personal_associated_data(&id, key_id),
        &pad(&inner),
    );
    let mut out = Vec::with_capacity(6 + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&PERSONAL_VERSION.to_be_bytes());
    out.extend_from_slice(&key_id.to_be_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    (id, out)
}

/// Opens personal record `id` with the generation its header names
/// ([`personal_key_id`]); a record whose inner kind and id do not give `id` is
/// [`RecordError::Malformed`].
pub fn open_personal(
    personal: &[u8; KEY_LEN],
    id: &str,
    data: &[u8],
) -> Result<Personal, RecordError> {
    let key_id = personal_key_id(data)?;
    let padded = unseal(
        personal,
        &data[6..6 + NONCE_LEN],
        &personal_associated_data(id, key_id),
        &data[6 + NONCE_LEN..],
    )?;
    let inner = unpad(&padded).map_err(|_| RecordError::Malformed)?;
    let mut parts = inner.splitn(3, |&b| b == 0);
    let (Some(kind), Some(inner_id), Some(plain)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(RecordError::Malformed);
    };
    let (Ok(kind), Ok(inner_id)) = (std::str::from_utf8(kind), std::str::from_utf8(inner_id))
    else {
        return Err(RecordError::Malformed);
    };
    if !valid_inner(kind) || !valid_inner(inner_id) || personal_id(personal, kind, inner_id) != id {
        return Err(RecordError::Malformed);
    }
    Ok(Personal {
        kind: kind.to_owned(),
        id: inner_id.to_owned(),
        plain: plain.to_vec(),
    })
}

/// One key of a [`KeySlots`] list. `Debug` hides the key.
#[derive(Clone, PartialEq, Eq)]
pub struct Slot {
    /// [`ACCOUNT_SLOT`], [`PERSONAL_SLOT`], or a kind of a newer build (kept as it is).
    pub kind: u8,
    /// The generation (0 for the account key).
    pub key_id: u32,
    /// The key.
    pub key: [u8; KEY_LEN],
}

impl fmt::Debug for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Slot({}, {}, ..)", self.kind, self.key_id)
    }
}

/// The keys of an account as a bundle or a pairing payload holds them: exactly one
/// account key, the generations of the personal key, and slots of kinds a newer build
/// added (kept unchanged when the list is sealed again).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct KeySlots {
    slots: Vec<Slot>,
}

impl KeySlots {
    /// The list with the account key alone.
    pub fn new(account: [u8; KEY_LEN]) -> Self {
        Self {
            slots: vec![Slot {
                kind: ACCOUNT_SLOT,
                key_id: 0,
                key: account,
            }],
        }
    }

    /// The account key.
    pub fn account(&self) -> &[u8; KEY_LEN] {
        &(self.slots.iter())
            .find(|s| s.kind == ACCOUNT_SLOT)
            .expect("a slot list always holds the account key")
            .key
    }

    /// Generation `key_id` of the personal key, if the list holds it.
    pub fn personal(&self, key_id: u32) -> Option<&[u8; KEY_LEN]> {
        (self.slots.iter())
            .find(|s| s.kind == PERSONAL_SLOT && s.key_id == key_id)
            .map(|s| &s.key)
    }

    /// The newest generation of the personal key: `(key_id, key)`.
    pub fn newest_personal(&self) -> Option<(u32, &[u8; KEY_LEN])> {
        (self.slots.iter())
            .filter(|s| s.kind == PERSONAL_SLOT)
            .max_by_key(|s| s.key_id)
            .map(|s| (s.key_id, &s.key))
    }

    /// Every slot, the account key first, then in the order they were added.
    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    /// Adds generation `key_id` (from 1) of the personal key; `false` (nothing changed)
    /// when the list holds that generation already or is full.
    pub fn add_personal(&mut self, key_id: u32, key: [u8; KEY_LEN]) -> bool {
        if key_id == 0 || self.personal(key_id).is_some() || self.slots.len() >= MAX_SLOTS {
            return false;
        }
        self.slots.push(Slot {
            kind: PERSONAL_SLOT,
            key_id,
            key,
        });
        true
    }

    /// The list's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + self.slots.len() * SLOT_LEN);
        out.push(SLOTS_VERSION);
        out.push(u8::try_from(self.slots.len()).expect("at most MAX_SLOTS slots"));
        for slot in &self.slots {
            out.push(slot.kind);
            out.extend_from_slice(&slot.key_id.to_be_bytes());
            out.extend_from_slice(&slot.key);
        }
        out
    }

    /// Parses a list: its version, exactly its length, one account key with `key_id`
    /// 0, no slot twice, personal generations from 1.
    pub fn decode(data: &[u8]) -> Result<Self, RecordError> {
        let [version, count, rest @ ..] = data else {
            return Err(RecordError::Truncated);
        };
        if *version != SLOTS_VERSION {
            return Err(RecordError::UnsupportedVersion(u16::from(*version)));
        }
        let count = usize::from(*count);
        if count > MAX_SLOTS || rest.len() != count * SLOT_LEN {
            return Err(RecordError::Malformed);
        }
        let mut slots: Vec<Slot> = Vec::with_capacity(count);
        for chunk in rest.as_chunks::<SLOT_LEN>().0 {
            let slot = Slot {
                kind: chunk[0],
                key_id: u32::from_be_bytes(chunk[1..5].try_into().expect("four bytes")),
                key: chunk[5..].try_into().expect("a key's length"),
            };
            let bad_id = match slot.kind {
                ACCOUNT_SLOT => slot.key_id != 0,
                PERSONAL_SLOT => slot.key_id == 0,
                _ => false,
            };
            if bad_id || (slots.iter()).any(|s| (s.kind, s.key_id) == (slot.kind, slot.key_id)) {
                return Err(RecordError::Malformed);
            }
            slots.push(slot);
        }
        let accounts = slots.iter().filter(|s| s.kind == ACCOUNT_SLOT).count();
        if accounts != 1 {
            return Err(RecordError::Malformed);
        }
        // The account key first, as `new` makes it.
        slots.sort_by_key(|s| s.kind != ACCOUNT_SLOT);
        Ok(Self { slots })
    }

    /// The list sealed as a record of `kind` ([`BUNDLE_KIND`] or [`PAIRING_KIND`], empty
    /// id) under `key` with `nonce`.
    pub fn seal(&self, key: &[u8; KEY_LEN], kind: &str, nonce: [u8; NONCE_LEN]) -> Vec<u8> {
        encrypt_record(key, kind, "", &self.encode(), nonce)
    }

    /// Opens a list sealed by [`KeySlots::seal`].
    pub fn open(key: &[u8; KEY_LEN], kind: &str, sealed: &[u8]) -> Result<Self, RecordError> {
        Self::decode(&open_record(key, kind, "", sealed)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_bound_to_kind_and_id() {
        let key = [1; 32];
        let sealed = encrypt_record(&key, "position", "p", b"data", [9; 12]);
        assert_eq!(&sealed[..2], &[0, 1]);
        assert_eq!(
            open_record(&key, "position", "p", &sealed).unwrap(),
            b"data"
        );
        for (kind, id) in [("annotation", "p"), ("position", "q"), ("positio", "np")] {
            assert_eq!(
                open_record(&key, kind, id, &sealed),
                Err(RecordError::Decrypt)
            );
        }
        let mut future = sealed.clone();
        future[1] = 2;
        assert_eq!(
            open_record(&key, "position", "p", &future),
            Err(RecordError::UnsupportedVersion(2))
        );
        assert_eq!(
            open_record(&key, "position", "p", &sealed[..20]),
            Err(RecordError::Truncated)
        );
    }

    fn note() -> Personal {
        Personal {
            kind: "annotation".into(),
            id: "0f8fad5b-d9cb-469f-a165-70867728950e".into(),
            plain: br#"{"note":"x"}"#.to_vec(),
        }
    }

    #[test]
    fn personal_records_hide_their_kind_and_are_bound_to_id_and_generation() {
        let key = [5; 32];
        let (id, sealed) = encrypt_personal(&key, 3, &note(), [7; 12]);
        assert_eq!(id, personal_id(&key, "annotation", &note().id));
        assert_eq!(id.len(), 43);
        // Padded: a small note and a position seal to the same size.
        let position = Personal {
            kind: "position".into(),
            id: "AAECAwQFBgcICQoLDA0ODw".into(),
            plain: b"{}".to_vec(),
        };
        let (_, small) = encrypt_personal(&key, 3, &position, [8; 12]);
        assert_eq!(sealed.len(), small.len());
        assert_eq!(sealed.len(), 6 + 12 + 256 + 16);
        assert_eq!(open_personal(&key, &id, &sealed).unwrap(), note());
        // Another id, key or generation in the header.
        let other = personal_id(&key, "annotation", "other");
        assert_eq!(
            open_personal(&key, &other, &sealed),
            Err(RecordError::Decrypt)
        );
        assert_eq!(
            open_personal(&[6; 32], &id, &sealed),
            Err(RecordError::Decrypt)
        );
        let mut moved = sealed.clone();
        moved[5] = 4;
        assert_eq!(open_personal(&key, &id, &moved), Err(RecordError::Decrypt));
        // A version 1 record is not a personal one, nor the other way round.
        assert_eq!(
            open_personal(&key, &id, &encrypt_record(&key, "p", &id, b"{}", [1; 12])),
            Err(RecordError::UnsupportedVersion(1))
        );
        assert_eq!(
            open_record(&key, "p", &id, &sealed),
            Err(RecordError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn a_personal_record_must_name_itself() {
        // Sealed under the right id and generation, but its inner kind and id give
        // another id: refused, so a device cannot be made to file it elsewhere.
        let key = [5; 32];
        let id = personal_id(&key, "annotation", "a");
        let ciphertext = seal(
            &key,
            [1; 12],
            &personal_associated_data(&id, 1),
            &pad(b"annotation\0b\0{}"),
        );
        let mut data = vec![0, 2, 0, 0, 0, 1];
        data.extend_from_slice(&[1; 12]);
        data.extend_from_slice(&ciphertext);
        assert_eq!(open_personal(&key, &id, &data), Err(RecordError::Malformed));
    }

    #[test]
    fn key_slots_round_trip_and_keep_unknown_kinds() {
        let mut slots = KeySlots::new([1; 32]);
        assert_eq!(slots.newest_personal(), None);
        assert!(slots.add_personal(1, [2; 32]));
        assert!(slots.add_personal(2, [3; 32]));
        assert!(!slots.add_personal(2, [4; 32]));
        assert!(!slots.add_personal(0, [4; 32]));
        assert_eq!(slots.newest_personal(), Some((2, &[3; 32])));
        let mut bytes = slots.encode();
        assert_eq!(bytes.len(), 2 + 3 * 37);
        // A slot of a newer build, before the account key.
        bytes[1] = 4;
        let mut future = vec![9, 0, 0, 0, 1];
        future.extend_from_slice(&[8; 32]);
        bytes.splice(2..2, future);
        let decoded = KeySlots::decode(&bytes).unwrap();
        assert_eq!(decoded.account(), &[1; 32]);
        assert_eq!(decoded.personal(1), Some(&[2; 32]));
        assert_eq!(decoded.slots()[0].kind, ACCOUNT_SLOT);
        assert!(decoded.slots().iter().any(|s| s.kind == 9));
        assert_eq!(KeySlots::decode(&decoded.encode()).unwrap(), decoded);
        assert!(!format!("{decoded:?}").contains("[1, 1"));
    }

    #[test]
    fn key_slots_refuse_what_the_format_forbids() {
        let good = {
            let mut s = KeySlots::new([1; 32]);
            s.add_personal(1, [2; 32]);
            s.encode()
        };
        let refused = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = good.clone();
            change(&mut bytes);
            KeySlots::decode(&bytes).unwrap_err()
        };
        assert_eq!(refused(&|b| b[0] = 1), RecordError::UnsupportedVersion(1));
        assert_eq!(refused(&|b| b.truncate(1)), RecordError::Truncated);
        assert_eq!(refused(&|b| b.push(0)), RecordError::Malformed);
        assert_eq!(refused(&|b| b[1] = 3), RecordError::Malformed);
        // The personal slot turned into a second account key, or generation 0.
        assert_eq!(
            refused(&|b| b[2 + 37] = ACCOUNT_SLOT),
            RecordError::Malformed
        );
        assert_eq!(refused(&|b| b[2 + 37 + 4] = 0), RecordError::Malformed);
        // No account key.
        assert_eq!(
            refused(&|b| {
                b[1] = 1;
                b.drain(2..2 + 37);
            }),
            RecordError::Malformed
        );
        // Sealed: bound to its kind.
        let slots = KeySlots::decode(&good).unwrap();
        let sealed = slots.seal(&[7; 32], BUNDLE_KIND, [3; 12]);
        assert_eq!(
            KeySlots::open(&[7; 32], BUNDLE_KIND, &sealed).unwrap(),
            slots
        );
        assert_eq!(
            KeySlots::open(&[7; 32], PAIRING_KIND, &sealed),
            Err(RecordError::Decrypt)
        );
        // A version 1 bundle (the account key alone, 32 bytes) is refused.
        let old = encrypt_record(&[7; 32], BUNDLE_KIND, "", &[1; 32], [3; 12]);
        assert_eq!(
            KeySlots::open(&[7; 32], BUNDLE_KIND, &old),
            Err(RecordError::UnsupportedVersion(1))
        );
    }
}
