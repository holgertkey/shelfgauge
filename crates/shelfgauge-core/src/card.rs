//! A library's published keys, their changes and its card (V3 Phase 48, concept 3.4
//! and section 4): what the hub serves when someone looks a library's address up, and
//! how the reader checks it against what it pinned (S14).
//!
//! - A [`KeySet`] is the library's three public keys (seal, mail, signing; S33) with a
//!   generation number, published together and pinned together.
//! - A [`KeyChange`] announces the next set, signed by the previous set's signing key
//!   (label `key_change`); it names the previous generation and signing key, so a
//!   reader that pinned only fingerprints can follow the chain.
//! - A [`Card`] is what anyone who knows the address sees: a name, a description,
//!   languages, the mode, the rules; signed by the current signing key (label `card`).
//!
//! Signed documents are `[version u8 = 1]` followed by compact JSON with sorted keys;
//! the signature covers these exact bytes, which the hub stores and serves as they are.
//! Each document binds the library (its public id), the hub and the key generation
//! inside, since the signature's label is the same for every library. Fields this
//! build does not know are read and ignored ([`Card::check_policy`] refuses them on the
//! hub, which is updated before the libraries).

use std::collections::BTreeMap;
use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::crypto::{
    self, FINGERPRINT_LEN, KeyKind, MailKey, PUBLIC_KEY_LEN, SIGNATURE_LEN, SealKey, SignLabel,
    SigningKey,
};

/// The version byte of a signed key change.
pub const KEY_CHANGE_VERSION: u8 = 1;

/// The version byte of a signed card.
pub const CARD_VERSION: u8 = 1;

/// The most characters of a card's name.
pub const MAX_NAME_CHARS: usize = 64;

/// The most characters of a card's description.
pub const MAX_DESCRIPTION_CHARS: usize = 500;

/// The most languages a card names.
pub const MAX_LANGUAGES: usize = 8;

/// A library that answers only its own accounts (the default).
pub const CLOSED: &str = "closed";

/// A library that takes requests for its catalog, each decided by its admin (V3
/// Phase 50).
pub const ON_REQUEST: &str = "on_request";

/// The modes a card may carry today (*strict for now*, S9: no automatic mode for
/// patterns).
pub const MODES: &[&str] = &[CLOSED, ON_REQUEST];

/// Why a key set, change or card is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CardError {
    /// Not a signed document of a known version, or not its JSON.
    #[error("not a signed document of this version")]
    Format,
    /// The signature does not verify.
    #[error("the signature does not verify")]
    Signature,
    /// The document names another library, hub, handle or generation.
    #[error("the document belongs to another library or key generation")]
    Binding,
    /// A key change that does not follow the current set.
    #[error("the key change does not follow the current keys")]
    Chain,
    /// A field the hub does not accept (too long, a refused field, an unknown mode).
    #[error("{0}")]
    Policy(&'static str),
}

impl CardError {
    /// A stable short name of the error (`format`, `signature`, `binding`, `chain`,
    /// `policy`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Format => "format",
            Self::Signature => "signature",
            Self::Binding => "binding",
            Self::Chain => "chain",
            Self::Policy(_) => "policy",
        }
    }
}

/// A 32-byte public key, base64url without padding in JSON.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey(pub [u8; PUBLIC_KEY_LEN]);

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl Serialize for PublicKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl<'de> Deserialize<'de> for PublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        decode_fixed(&text)
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom("not a 32-byte base64url key"))
    }
}

/// `text` as exactly `N` bytes of base64url without padding.
fn decode_fixed<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() > N.div_ceil(3) * 4 {
        return None;
    }
    URL_SAFE_NO_PAD.decode(text).ok()?.try_into().ok()
}

/// A library's public keys of one generation (S33: one key pair, one use).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeySet {
    /// The generation, from 1; each set the library publishes has a higher one.
    pub generation: u32,
    /// The mail key (HPKE Auth mode: its replies and automatic letters).
    pub mail: PublicKey,
    /// The seal key (HPKE Base mode: requests sealed to the library).
    pub seal: PublicKey,
    /// The signing key (Ed25519: the card and the next key change).
    pub signing: PublicKey,
}

/// The fingerprints of a [`KeySet`]'s keys, what a reader pins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprints {
    /// Of the seal key.
    pub seal: [u8; FINGERPRINT_LEN],
    /// Of the mail key.
    pub mail: [u8; FINGERPRINT_LEN],
    /// Of the signing key.
    pub signing: [u8; FINGERPRINT_LEN],
}

impl KeySet {
    /// The public keys of the private ones, as generation `generation`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::card::KeySet;
    /// use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};
    ///
    /// let set = KeySet::of(
    ///     1,
    ///     &SealKey::from_seed([1; 32]),
    ///     &MailKey::from_seed([2; 32]),
    ///     &SigningKey::from_seed([3; 32]),
    /// );
    /// assert_eq!(set.signing.0, SigningKey::from_seed([3; 32]).public());
    /// ```
    pub fn of(generation: u32, seal: &SealKey, mail: &MailKey, signing: &SigningKey) -> Self {
        Self {
            generation,
            mail: PublicKey(mail.public()),
            seal: PublicKey(seal.public()),
            signing: PublicKey(signing.public()),
        }
    }

    /// The fingerprints of the three keys, each under its own kind.
    pub fn fingerprints(&self) -> Fingerprints {
        Fingerprints {
            seal: crypto::fingerprint(KeyKind::Seal, &self.seal.0),
            mail: crypto::fingerprint(KeyKind::Mail, &self.mail.0),
            signing: crypto::fingerprint(KeyKind::Signing, &self.signing.0),
        }
    }
}

/// A signed document: its exact bytes and the signature over them.
#[derive(Clone, PartialEq, Eq)]
pub struct Signed {
    /// `[version]` ‖ compact JSON.
    pub data: Vec<u8>,
    /// The Ed25519 signature of `data` under the document's label.
    pub signature: [u8; SIGNATURE_LEN],
}

impl fmt::Debug for Signed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signed")
            .field("bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}

/// [`Signed`] as JSON: `{ "data": base64url, "signature": base64url }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedJson {
    /// The document's bytes.
    pub data: String,
    /// The signature.
    pub signature: String,
}

impl From<&Signed> for SignedJson {
    fn from(signed: &Signed) -> Self {
        Self {
            data: URL_SAFE_NO_PAD.encode(&signed.data),
            signature: URL_SAFE_NO_PAD.encode(signed.signature),
        }
    }
}

impl SignedJson {
    /// The document, if both fields decode (`data` at most `max` bytes).
    pub fn decode(&self, max: usize) -> Result<Signed, CardError> {
        if self.data.len() > max.div_ceil(3) * 4 {
            return Err(CardError::Policy("the document is too large"));
        }
        let data = URL_SAFE_NO_PAD
            .decode(&self.data)
            .map_err(|_| CardError::Format)?;
        let signature = decode_fixed(&self.signature).ok_or(CardError::Format)?;
        Ok(Signed { data, signature })
    }
}

/// `[version]` ‖ the compact JSON of `value` with sorted keys.
fn encode<T: Serialize>(version: u8, value: &T) -> Vec<u8> {
    // Through `Value`: its maps are sorted (no `preserve_order` in this workspace).
    let value = serde_json::to_value(value).expect("documents serialize");
    let mut out = vec![version];
    out.extend(serde_json::to_vec(&value).expect("values serialize"));
    out
}

/// The JSON of a document of `version`.
fn decode<T: for<'de> Deserialize<'de>>(version: u8, data: &[u8]) -> Result<T, CardError> {
    match data.split_first() {
        Some((v, json)) if *v == version => {
            serde_json::from_slice(json).map_err(|_| CardError::Format)
        }
        _ => Err(CardError::Format),
    }
}

/// What a key change binds: the library and its hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding<'a> {
    /// The library's public id (as the hub writes it: 32 hex digits).
    pub library: &'a str,
    /// The hub's name ([`crate::address::normalize_hub`]).
    pub hub: &'a str,
}

/// The generation and signing key a [`KeyChange`] follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Previous {
    /// The previous set's generation.
    pub generation: u32,
    /// The previous set's signing key, which signs the change.
    pub signing: PublicKey,
}

/// The announcement of a new key set, signed by the previous set's signing key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyChange {
    /// When it was made (Unix seconds).
    pub at: i64,
    /// The hub's name.
    pub hub: String,
    /// The new set.
    pub keys: KeySet,
    /// The library's public id (32 hex digits).
    pub library: String,
    /// The set it follows.
    pub previous: Previous,
}

impl KeyChange {
    /// The change from `old` (whose signing key `signing` is) to `new`, signed.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::card::{Binding, KeyChange, KeySet};
    /// use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};
    ///
    /// let set = |g: u32, s: u8| KeySet::of(
    ///     g, &SealKey::from_seed([s; 32]), &MailKey::from_seed([s; 32]),
    ///     &SigningKey::from_seed([s; 32]),
    /// );
    /// let (old, new) = (set(1, 1), set(2, 2));
    /// let here = Binding { library: "AAAA", hub: "hub.example.org" };
    /// let signed = KeyChange::sign(&SigningKey::from_seed([1; 32]), &old, &new, &here, 100);
    /// let change = KeyChange::open(&signed, &old, &here).unwrap();
    /// assert_eq!(change.keys, new);
    /// ```
    pub fn sign(
        signing: &SigningKey,
        old: &KeySet,
        new: &KeySet,
        binding: &Binding<'_>,
        at: i64,
    ) -> Signed {
        let change = Self {
            at,
            hub: binding.hub.to_owned(),
            keys: new.clone(),
            library: binding.library.to_owned(),
            previous: Previous {
                generation: old.generation,
                signing: old.signing,
            },
        };
        let data = encode(KEY_CHANGE_VERSION, &change);
        let signature = crypto::sign(signing, SignLabel::KeyChange, &data);
        Signed { data, signature }
    }

    /// Reads `signed` without checking it (to learn which set it follows).
    pub fn read(signed: &Signed) -> Result<Self, CardError> {
        decode(KEY_CHANGE_VERSION, &signed.data)
    }

    /// The change in `signed`, checked: it follows `current` (generation and signing
    /// key), is signed by it, names `binding` and raises the generation.
    pub fn open(
        signed: &Signed,
        current: &KeySet,
        binding: &Binding<'_>,
    ) -> Result<Self, CardError> {
        let change = Self::read(signed)?;
        if change.previous.generation != current.generation
            || change.previous.signing != current.signing
        {
            return Err(CardError::Chain);
        }
        change.verify(signed, binding)?;
        Ok(change)
    }

    /// Checks the signature by `previous.signing`, the binding and the generation.
    fn verify(&self, signed: &Signed, binding: &Binding<'_>) -> Result<(), CardError> {
        crypto::verify(
            &self.previous.signing.0,
            SignLabel::KeyChange,
            &signed.data,
            &signed.signature,
        )
        .map_err(|_| CardError::Signature)?;
        if self.library != binding.library || self.hub != binding.hub {
            return Err(CardError::Binding);
        }
        if self.keys.generation <= self.previous.generation {
            return Err(CardError::Chain);
        }
        Ok(())
    }
}

/// A library's card (concept 3.4): public, signed by the library's current signing
/// key. Optional fields are left out when empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    /// When it was made (Unix seconds).
    pub at: i64,
    /// A break ("off until"): in the format, refused by the hub (S7).
    #[serde(rename = "break", default, skip_serializing_if = "Option::is_none")]
    pub break_until: Option<Value>,
    /// A short description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The key generation whose signing key signs the card.
    pub generation: u32,
    /// The library's handle.
    pub handle: String,
    /// The hub's name.
    pub hub: String,
    /// Languages of the library (BCP 47 tags).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    /// The library's public id (32 hex digits).
    pub library: String,
    /// How it answers others: [`CLOSED`] (only its own accounts) or [`ON_REQUEST`].
    pub mode: String,
    /// The display name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// The lending rules (empty until lending to others exists).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub rules: Map<String, Value>,
    /// The contact window: in the format, refused by the hub (S7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<Value>,
    /// Fields of a newer format, kept to be refused by policy.
    #[serde(flatten, skip_serializing)]
    pub unknown: BTreeMap<String, Value>,
}

/// What a card binds: the library, its hub and its handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardBinding<'a> {
    /// The library's public id (32 hex digits).
    pub library: &'a str,
    /// The hub's name.
    pub hub: &'a str,
    /// The library's handle.
    pub handle: &'a str,
}

impl Card {
    /// The card signed by `signing`, the signing key of the set `generation` names.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::card::{Card, CardBinding, KeySet};
    /// use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};
    ///
    /// let signing = SigningKey::from_seed([3; 32]);
    /// let keys = KeySet::of(1, &SealKey::from_seed([1; 32]), &MailKey::from_seed([2; 32]), &signing);
    /// let card = Card {
    ///     at: 100, generation: 1, handle: "smiths".into(), hub: "hub.example.org".into(),
    ///     library: "AAAA".into(), mode: "closed".into(), name: "The Smiths".into(),
    ///     ..Card::default()
    /// };
    /// let signed = card.sign(&signing);
    /// let here = CardBinding { library: "AAAA", hub: "hub.example.org", handle: "smiths" };
    /// assert_eq!(Card::open(&signed, &keys, &here).unwrap().name, "The Smiths");
    /// ```
    pub fn sign(&self, signing: &SigningKey) -> Signed {
        let data = encode(CARD_VERSION, self);
        let signature = crypto::sign(signing, SignLabel::Card, &data);
        Signed { data, signature }
    }

    /// Reads `signed` without checking it (to learn the hub it names).
    pub fn read(signed: &Signed) -> Result<Self, CardError> {
        decode(CARD_VERSION, &signed.data)
    }

    /// The card in `signed`, checked: signed by `keys`' signing key, of `keys`'
    /// generation, naming `binding`.
    pub fn open(
        signed: &Signed,
        keys: &KeySet,
        binding: &CardBinding<'_>,
    ) -> Result<Self, CardError> {
        crypto::verify(
            &keys.signing.0,
            SignLabel::Card,
            &signed.data,
            &signed.signature,
        )
        .map_err(|_| CardError::Signature)?;
        let card: Self = decode(CARD_VERSION, &signed.data)?;
        if card.generation != keys.generation
            || card.library != binding.library
            || card.hub != binding.hub
            || card.handle != binding.handle
        {
            return Err(CardError::Binding);
        }
        Ok(card)
    }

    /// What the hub accepts (*strict for now*): the lengths, a known mode, no rules
    /// yet, no window nor break (S7), no field of a newer format.
    pub fn check_policy(&self) -> Result<(), CardError> {
        if self.name.chars().count() > MAX_NAME_CHARS {
            return Err(CardError::Policy("the name is too long"));
        }
        if self.description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(CardError::Policy("the description is too long"));
        }
        if self.languages.len() > MAX_LANGUAGES {
            return Err(CardError::Policy("too many languages"));
        }
        if !self.languages.iter().all(|tag| language_tag(tag)) {
            return Err(CardError::Policy("not a language tag"));
        }
        if !MODES.contains(&self.mode.as_str()) {
            return Err(CardError::Policy("this mode is not accepted"));
        }
        if !self.rules.is_empty() {
            return Err(CardError::Policy("rules are not accepted yet"));
        }
        if self.window.is_some() || self.break_until.is_some() {
            return Err(CardError::Policy(
                "the contact window and a break are not shown on a card",
            ));
        }
        if !self.unknown.is_empty() {
            return Err(CardError::Policy("a field this hub does not know"));
        }
        Ok(())
    }
}

/// Whether `tag` looks like a BCP 47 language tag: subtags of 1–8 letters or digits
/// joined by `-`, the first of 2–8 letters, at most 35 characters.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::card::language_tag;
///
/// assert!(language_tag("en"));
/// assert!(language_tag("pt-BR"));
/// assert!(!language_tag("english language"));
/// assert!(!language_tag("e"));
/// ```
pub fn language_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let first = parts.next().unwrap_or("");
    tag.len() <= 35
        && (2..=8).contains(&first.len())
        && first.chars().all(|c| c.is_ascii_alphabetic())
        && parts.all(|p| (1..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// What a reader keeps of a library it looked up (a personal record `pin`, S14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    /// The address as it was looked up (`smiths@hub.example.org`).
    pub address: String,
    /// The library's public id (32 hex digits).
    pub library: String,
    /// The pinned key generation.
    pub generation: u32,
    /// The pinned keys' fingerprints (base64url).
    pub fingerprints: PinnedFingerprints,
    /// The card's name when pinned (may be empty).
    #[serde(default)]
    pub name: String,
    /// When it was pinned or last moved (Unix seconds).
    pub pinned_at: i64,
    /// When the record last changed (Unix seconds): the newer wins in the sync and an
    /// Import, as for every personal record.
    #[serde(default)]
    pub updated_at: i64,
}

/// The fingerprints in a [`Pin`], base64url.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedFingerprints {
    /// Of the seal key.
    pub seal: String,
    /// Of the mail key.
    pub mail: String,
    /// Of the signing key.
    pub signing: String,
}

impl From<Fingerprints> for PinnedFingerprints {
    fn from(f: Fingerprints) -> Self {
        Self {
            seal: URL_SAFE_NO_PAD.encode(f.seal),
            mail: URL_SAFE_NO_PAD.encode(f.mail),
            signing: URL_SAFE_NO_PAD.encode(f.signing),
        }
    }
}

/// The hub's answer to a lookup of a library (`POST /api/lookup`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    /// The library's public id (32 hex digits).
    pub library: String,
    /// Its handle.
    pub handle: String,
    /// Its current keys (none: it runs an older shelfgauge).
    pub keys: Option<KeySet>,
    /// Its card, if it published one.
    #[serde(default)]
    pub card: Option<SignedJson>,
    /// The key changes after the generation the request named, oldest first.
    #[serde(default)]
    pub changes: Vec<SignedJson>,
}

/// The largest signed document a reader reads from a lookup.
pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024;

/// What a reader makes of a lookup against its pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The library exists but has published no keys (an older shelfgauge).
    NoKeys,
    /// Nothing was pinned: pin [`Judged::pin`] now.
    New,
    /// The pinned keys are the current ones.
    Same,
    /// The keys changed along a chain of changes each signed by the keys before it;
    /// `at` is when the last one was made.
    SignedChange {
        /// When the newest change was made (Unix seconds).
        at: i64,
    },
    /// The keys changed without a signed chain from the pinned ones (or the card does
    /// not verify): warn before going on.
    Changed,
    /// The address now names another library.
    OtherLibrary,
}

impl Verdict {
    /// A stable short name (`no_keys`, `new`, `same`, `signed_change`, `changed`,
    /// `other_library`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoKeys => "no_keys",
            Self::New => "new",
            Self::Same => "same",
            Self::SignedChange { .. } => "signed_change",
            Self::Changed => "changed",
            Self::OtherLibrary => "other_library",
        }
    }
}

/// A lookup judged: the verdict, the card if it verifies, and the pin to keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    /// What to tell the person.
    pub verdict: Verdict,
    /// The card, verified against the current keys and the address.
    pub card: Option<Card>,
    /// The pin of the current keys (kept at once for `New`, `Same` and
    /// `SignedChange`, after the person's Continue for `Changed` and `OtherLibrary`;
    /// none for `NoKeys`).
    pub pin: Option<Pin>,
}

/// Judges the hub's answer `found` for `address` on hub `hub` against `pin`, at `now`.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::card::{judge, Found, KeySet, Verdict};
/// use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};
///
/// let keys = KeySet::of(1, &SealKey::from_seed([1; 32]), &MailKey::from_seed([2; 32]),
///     &SigningKey::from_seed([3; 32]));
/// let found = Found { library: "AAAA".into(), handle: "smiths".into(), keys: Some(keys),
///     card: None, changes: vec![] };
/// let first = judge(&found, "smiths@hub.example.org", "hub.example.org", None, 100);
/// assert_eq!(first.verdict, Verdict::New);
/// let again = judge(&found, "smiths@hub.example.org", "hub.example.org", first.pin.as_ref(), 200);
/// assert_eq!(again.verdict, Verdict::Same);
/// ```
pub fn judge(found: &Found, address: &str, hub: &str, pin: Option<&Pin>, now: i64) -> Judged {
    let Some(keys) = &found.keys else {
        return Judged {
            verdict: Verdict::NoKeys,
            card: None,
            pin: None,
        };
    };
    let binding = CardBinding {
        library: &found.library,
        hub,
        handle: &found.handle,
    };
    let card = (found.card.as_ref()).map(|c| {
        c.decode(MAX_DOCUMENT_BYTES)
            .and_then(|s| Card::open(&s, keys, &binding))
    });
    let card_broken = matches!(card, Some(Err(_)));
    let card = card.and_then(Result::ok);
    let fingerprints = keys.fingerprints();
    let new_pin = Pin {
        address: address.to_owned(),
        library: found.library.clone(),
        generation: keys.generation,
        fingerprints: fingerprints.into(),
        name: card.as_ref().map(|c| c.name.clone()).unwrap_or_default(),
        pinned_at: now,
        updated_at: now,
    };
    let verdict = match pin {
        _ if card_broken => Verdict::Changed,
        None => Verdict::New,
        Some(pin) if pin.library != found.library => Verdict::OtherLibrary,
        Some(pin) => follow(
            pin,
            keys,
            &found.changes,
            &Binding {
                library: &found.library,
                hub,
            },
        ),
    };
    let pin = match (&verdict, pin) {
        // An unchanged pin keeps its times and address; a new name of the library is a
        // change of the record (the newer wins in the sync).
        (Verdict::Same, Some(old)) if old.name == new_pin.name => Some(old.clone()),
        (Verdict::Same, Some(old)) => Some(Pin {
            name: new_pin.name.clone(),
            updated_at: now,
            ..old.clone()
        }),
        _ => Some(new_pin),
    };
    Judged { verdict, card, pin }
}

/// Follows `changes` from the pinned keys to `current`.
fn follow(pin: &Pin, current: &KeySet, changes: &[SignedJson], binding: &Binding<'_>) -> Verdict {
    let pinned_signing = &pin.fingerprints.signing;
    let fingerprint_of =
        |key: &PublicKey| URL_SAFE_NO_PAD.encode(crypto::fingerprint(KeyKind::Signing, &key.0));
    if pin.generation == current.generation {
        let same = PinnedFingerprints::from(current.fingerprints()) == pin.fingerprints;
        return if same {
            Verdict::Same
        } else {
            Verdict::Changed
        };
    }
    // The first change must follow the pinned generation and its signing key.
    let mut generation = pin.generation;
    let mut signing: Option<PublicKey> = None;
    for json in changes {
        let Ok(signed) = json.decode(MAX_DOCUMENT_BYTES) else {
            return Verdict::Changed;
        };
        let Ok(change) = KeyChange::read(&signed) else {
            return Verdict::Changed;
        };
        if change.previous.generation < generation {
            continue; // before the pin
        }
        let follows = change.previous.generation == generation
            && match signing {
                Some(key) => key == change.previous.signing,
                None => fingerprint_of(&change.previous.signing) == *pinned_signing,
            };
        if !follows || change.verify(&signed, binding).is_err() {
            return Verdict::Changed;
        }
        generation = change.keys.generation;
        signing = Some(change.keys.signing);
        if change.keys == *current {
            return Verdict::SignedChange { at: change.at };
        }
    }
    Verdict::Changed
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB: &str = "hub.example.org";
    const LIB: &str = "bGlicmFyeQ";

    fn set(generation: u32, seed: u8) -> (KeySet, SigningKey) {
        let signing = SigningKey::from_seed([seed; 32]);
        let keys = KeySet::of(
            generation,
            &SealKey::from_seed([seed; 32]),
            &MailKey::from_seed([seed; 32]),
            &signing,
        );
        (keys, signing)
    }

    fn here() -> Binding<'static> {
        Binding {
            library: LIB,
            hub: HUB,
        }
    }

    fn card(generation: u32) -> Card {
        Card {
            at: 5,
            generation,
            handle: "smiths".into(),
            hub: HUB.into(),
            library: LIB.into(),
            mode: "closed".into(),
            name: "Smiths".into(),
            languages: vec!["en".into(), "ru".into()],
            ..Card::default()
        }
    }

    fn found(keys: &KeySet, card: Option<&Signed>, changes: &[Signed]) -> Found {
        Found {
            library: LIB.into(),
            handle: "smiths".into(),
            keys: Some(keys.clone()),
            card: card.map(SignedJson::from),
            changes: changes.iter().map(SignedJson::from).collect(),
        }
    }

    #[test]
    fn documents_are_versioned_sorted_json() {
        let (keys, signing) = set(1, 1);
        let signed = card(1).sign(&signing);
        assert_eq!(signed.data[0], CARD_VERSION);
        let text = std::str::from_utf8(&signed.data[1..]).unwrap();
        assert!(
            text.starts_with(r#"{"at":5,"generation":1,"handle":"smiths""#),
            "{text}"
        );
        assert!(!text.contains("window") && !text.contains("description"));
        let back = Card::open(
            &signed,
            &keys,
            &CardBinding {
                library: LIB,
                hub: HUB,
                handle: "smiths",
            },
        )
        .unwrap();
        assert_eq!(back, card(1));
    }

    #[test]
    fn a_card_opens_only_for_its_library_and_keys() {
        let (keys, signing) = set(1, 1);
        let (other, other_signing) = set(1, 2);
        let signed = card(1).sign(&signing);
        let bind = |handle| CardBinding {
            library: LIB,
            hub: HUB,
            handle,
        };
        assert_eq!(
            Card::open(&signed, &other, &bind("smiths")),
            Err(CardError::Signature)
        );
        assert_eq!(
            Card::open(&signed, &keys, &bind("brothers")),
            Err(CardError::Binding)
        );
        let mut flipped = signed.clone();
        flipped.data[3] ^= 1;
        assert_eq!(
            Card::open(&flipped, &keys, &bind("smiths")),
            Err(CardError::Signature)
        );
        // Signed by another generation's key: refused by the binding.
        let (keys2, _) = set(2, 1);
        assert_eq!(
            Card::open(&signed, &keys2, &bind("smiths")),
            Err(CardError::Binding)
        );
        // A card signed under the key change label does not open as a card.
        let as_change = Signed {
            data: signed.data.clone(),
            signature: crypto::sign(&other_signing, SignLabel::KeyChange, &signed.data),
        };
        assert_eq!(
            Card::open(&as_change, &other, &bind("smiths")),
            Err(CardError::Signature)
        );
    }

    #[test]
    fn the_policy_refuses_window_break_rules_modes_and_unknown_fields() {
        assert_eq!(card(1).check_policy(), Ok(()));
        let refused = |c: Card| assert!(matches!(c.check_policy(), Err(CardError::Policy(_))));
        refused(Card {
            window: Some(Value::from("19-23")),
            ..card(1)
        });
        refused(Card {
            break_until: Some(Value::from(1)),
            ..card(1)
        });
        assert_eq!(
            Card {
                mode: ON_REQUEST.into(),
                ..card(1)
            }
            .check_policy(),
            Ok(())
        );
        refused(Card {
            mode: "automatic".into(),
            ..card(1)
        });
        refused(Card {
            name: "x".repeat(MAX_NAME_CHARS + 1),
            ..card(1)
        });
        refused(Card {
            description: "x".repeat(MAX_DESCRIPTION_CHARS + 1),
            ..card(1)
        });
        refused(Card {
            languages: vec!["en".into(); MAX_LANGUAGES + 1],
            ..card(1)
        });
        refused(Card {
            languages: vec!["English".into(), "e n".into()],
            ..card(1)
        });
        let mut rules = Map::new();
        rules.insert("books_per_day".into(), Value::from(3));
        refused(Card { rules, ..card(1) });
        // A field of a newer format is read, and refused by policy.
        let (keys, signing) = set(1, 1);
        let mut value = serde_json::to_value(card(1)).unwrap();
        value["future"] = Value::from(1);
        value["window"] = Value::from("19-23");
        let data = encode(CARD_VERSION, &value);
        let signed = Signed {
            signature: crypto::sign(&signing, SignLabel::Card, &data),
            data,
        };
        let read = Card::open(
            &signed,
            &keys,
            &CardBinding {
                library: LIB,
                hub: HUB,
                handle: "smiths",
            },
        )
        .unwrap();
        assert!(read.unknown.contains_key("future") && read.window.is_some());
        assert!(read.check_policy().is_err());
        // The name counts characters, not bytes.
        assert_eq!(
            Card {
                name: "Я".repeat(MAX_NAME_CHARS),
                ..card(1)
            }
            .check_policy(),
            Ok(())
        );
    }

    #[test]
    fn a_key_change_opens_only_after_its_current_set() {
        let (k1, s1) = set(1, 1);
        let (k2, s2) = set(2, 2);
        let (k3, _) = set(3, 3);
        let signed = KeyChange::sign(&s1, &k1, &k2, &here(), 10);
        assert_eq!(KeyChange::open(&signed, &k1, &here()).unwrap().keys, k2);
        assert_eq!(
            KeyChange::open(&signed, &k2, &here()),
            Err(CardError::Chain)
        );
        let elsewhere = Binding {
            library: LIB,
            hub: "other.example.org",
        };
        assert_eq!(
            KeyChange::open(&signed, &k1, &elsewhere),
            Err(CardError::Binding)
        );
        // Signed by a key that is not the previous one.
        let forged = KeyChange::sign(&s2, &k1, &k3, &here(), 10);
        assert_eq!(
            KeyChange::open(&forged, &k1, &here()),
            Err(CardError::Signature)
        );
        // The generation must rise.
        let (k1b, _) = set(1, 4);
        let back = KeyChange::sign(&s1, &k1, &k1b, &here(), 10);
        assert_eq!(KeyChange::open(&back, &k1, &here()), Err(CardError::Chain));
        assert_eq!(
            KeyChange::read(&Signed {
                data: vec![2, b'{', b'}'],
                signature: [0; 64]
            }),
            Err(CardError::Format)
        );
    }

    #[test]
    fn judging_follows_signed_chains_and_warns_otherwise() {
        let (k1, s1) = set(1, 1);
        let (k2, s2) = set(2, 2);
        let (k3, s3) = set(3, 3);
        let address = "smiths@hub.example.org";
        let first = judge(
            &found(&k1, Some(&card(1).sign(&s1)), &[]),
            address,
            HUB,
            None,
            1,
        );
        assert_eq!(first.verdict, Verdict::New);
        assert_eq!(first.card.as_ref().unwrap().name, "Smiths");
        let pin = first.pin.unwrap();
        assert_eq!(pin.name, "Smiths");

        let same = judge(&found(&k1, None, &[]), address, HUB, Some(&pin), 9);
        assert_eq!(same.verdict, Verdict::Same);
        assert_eq!(same.pin.unwrap().pinned_at, 1);

        let c12 = KeyChange::sign(&s1, &k1, &k2, &here(), 20);
        let c23 = KeyChange::sign(&s2, &k2, &k3, &here(), 30);
        let chained = judge(
            &found(&k3, Some(&card(3).sign(&s3)), &[c12.clone(), c23.clone()]),
            address,
            HUB,
            Some(&pin),
            40,
        );
        assert_eq!(chained.verdict, Verdict::SignedChange { at: 30 });
        assert_eq!(chained.pin.as_ref().unwrap().generation, 3);

        // A gap in the chain, a reset (no chain) or a forged link: a warning.
        let gap = judge(
            &found(&k3, None, std::slice::from_ref(&c23)),
            address,
            HUB,
            Some(&pin),
            40,
        );
        assert_eq!(gap.verdict, Verdict::Changed);
        let (k2x, _) = set(2, 9);
        let reset = judge(&found(&k2x, None, &[]), address, HUB, Some(&pin), 40);
        assert_eq!(reset.verdict, Verdict::Changed);
        let forged = KeyChange::sign(&s3, &k1, &k2, &here(), 20);
        let bad = judge(&found(&k2, None, &[forged]), address, HUB, Some(&pin), 40);
        assert_eq!(bad.verdict, Verdict::Changed);
        // Same generation, other keys.
        let swapped = judge(
            &found(&k2x, None, &[]),
            address,
            HUB,
            Some(&Pin {
                generation: 2,
                ..pin.clone()
            }),
            40,
        );
        assert_eq!(swapped.verdict, Verdict::Changed);
        // A card that does not verify is a warning too.
        let broken = judge(
            &found(&k1, Some(&card(1).sign(&s2)), &[]),
            address,
            HUB,
            Some(&pin),
            9,
        );
        assert_eq!(broken.verdict, Verdict::Changed);
        assert!(broken.card.is_none());
        // Another library under the same handle.
        let other = Found {
            library: "b3RoZXI".into(),
            ..found(&k1, None, &[])
        };
        assert_eq!(
            judge(&other, address, HUB, Some(&pin), 9).verdict,
            Verdict::OtherLibrary
        );
        // No keys yet.
        let none = Found {
            keys: None,
            ..found(&k1, None, &[])
        };
        let judged = judge(&none, address, HUB, Some(&pin), 9);
        assert_eq!((judged.verdict, judged.pin), (Verdict::NoKeys, None));
    }
}
