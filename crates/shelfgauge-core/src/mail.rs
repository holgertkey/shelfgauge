//! Letters between people about books (V3 Phase 53, concept section 3.3, decisions 11
//! and 17): the person's mail key, the letter's format and its sealing. Both sides use
//! it: the hub's reader app (through the WASM binding) and the library, which answers
//! letters to its address.
//!
//! - **The mail key** of a person ([`mail_key`]) is made from a generation of the
//!   personal key: `MailKey::from_seed(HMAC-SHA256(personal key, "shelfgauge mail seed
//!   v1"))`, so every device holding that generation has it, and pairing and the
//!   recovery copy carry it without a slot of its own. Its generation is the personal
//!   key's; a new personal generation makes a new mail key. A library's mail key is
//!   one of its three key pairs (Phase 48).
//! - **The letter** ([`Letter`]): `[version u8 = 1]` ‖ compact JSON, [`pad`]ded, sealed
//!   with HPKE Auth mode ([`crypto::seal_letter`], label `letter`) from the sender's
//!   mail key to the recipient's current one, `key_id` the recipient's generation. Its
//!   context ([`context`]) is the sender's public id ‖ the recipient's public id ‖ the
//!   letter's id (the MSGID: a resend writes nothing twice), so a letter written
//!   again under another sender, recipient or id does not open. Only the recipient
//!   opens it, and the sender's key proves the sender to the recipient alone
//!   (deniable: static-static X25519, no signature).
//! - **Attachments** are references, never files: a book of a library's catalog, a
//!   quote with its book and place, a place in a book. Each is a JSON object with a
//!   `type`; types this build does not know are kept as they are (a later build's),
//!   and unknown fields of the letter too.
//!
//! As everywhere in this crate the caller supplies the randomness (the letter id, the
//! ephemeral seed). Never logged: the letter, its text, its attachments, the name in
//! it, keys.

use std::collections::BTreeMap;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

use crate::crypto::{self, CryptoError, MailKey, MailLabel, PUBLIC_KEY_LEN, SEED_LEN};
use crate::keys::KEY_LEN;
use crate::mailbox::{ID_LEN, valid_record_id};
use crate::publication::{pad, unpad};

/// The version byte of a letter's plaintext.
pub const LETTER_VERSION: u8 = 1;

/// The longest letter id (a client-made id: 16 random bytes in base64url are 22).
pub const MAX_LETTER_ID: usize = 64;

/// The longest display name of the sender, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// The longest text of a letter, in characters: a bound of the format; the hub's
/// `[mail] max_letter_bytes` is the limit that counts.
pub const MAX_TEXT_CHARS: usize = 32_000;

/// The most attachments of a letter.
pub const MAX_ATTACHMENTS: usize = 5;

/// The longest [`Letter::quote`], in characters (V3 Phase 53.2).
pub const MAX_QUOTE_CHARS: usize = 500;

/// An attachment: a book of a library's catalog (`library`, `book`, `title`,
/// `authors`).
pub const BOOK: &str = "book";

/// An attachment: a quote (`book`, `text`, `place`; `title`, the book's, optional).
pub const QUOTE: &str = "quote";

/// An attachment: a place in a book (`book`, `place`; `title`, the book's, optional).
pub const PLACE: &str = "place";

/// The attachment types this build shows.
pub const ATTACHMENT_TYPES: &[&str] = &[BOOK, QUOTE, PLACE];

/// The label of the mail seed made from a personal key.
const SEED_LABEL: &[u8] = b"shelfgauge mail seed v1";

/// Why a letter cannot be sealed or opened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailError {
    /// Not of a known version, not its JSON, or a field out of its bounds.
    #[error("not a letter of this version: {0}")]
    Format(&'static str),
    /// Sealing failed, or it does not open (another key, sender, recipient or id).
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

/// The mail seed of a generation of the personal key: `HMAC-SHA256(personal,
/// "shelfgauge mail seed v1")`. [`MailKey::from_seed`] makes the key pair of it.
pub fn mail_seed(personal: &[u8; KEY_LEN]) -> [u8; SEED_LEN] {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(personal)
        .expect("HMAC takes keys of any length");
    mac.update(SEED_LABEL);
    mac.finalize().into_bytes().into()
}

/// The person's mail key of a generation of the personal key.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::mail::mail_key;
///
/// let key = mail_key(&[7; 32]);
/// assert_eq!(key.public(), mail_key(&[7; 32]).public());
/// assert_ne!(key.public(), mail_key(&[8; 32]).public());
/// ```
pub fn mail_key(personal: &[u8; KEY_LEN]) -> MailKey {
    MailKey::from_seed(mail_seed(personal))
}

/// Whether `id` is a valid letter id: a record id of at most [`MAX_LETTER_ID`]
/// characters.
pub fn valid_letter_id(id: &str) -> bool {
    id.len() <= MAX_LETTER_ID && valid_record_id(id)
}

/// The context a letter is sealed with: the sender's public id, the recipient's public
/// id (an account's or a library's) and the letter id, in this order (the ids of fixed
/// length, so the bytes are unambiguous).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::mail::context;
///
/// assert_eq!(context(&[1; 16], &[2; 16], "l1").unwrap().len(), 16 + 16 + 2);
/// assert!(context(&[1; 16], &[2; 16], "a/b").is_err());
/// ```
pub fn context(
    sender: &[u8; ID_LEN],
    recipient: &[u8; ID_LEN],
    letter_id: &str,
) -> Result<Vec<u8>, MailError> {
    if !valid_letter_id(letter_id) {
        return Err(MailError::Format("id"));
    }
    let mut out = Vec::with_capacity(2 * ID_LEN + letter_id.len());
    out.extend_from_slice(sender);
    out.extend_from_slice(recipient);
    out.extend_from_slice(letter_id.as_bytes());
    Ok(out)
}

/// Who wrote a letter, as the letter itself says (the hub's stamp says which account).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct From {
    /// The display name (at most [`MAX_NAME_CHARS`]); a library's reply gives the
    /// library's name, and the admin's after it if they chose to.
    pub name: String,
    /// Fields of a later build, kept.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// A letter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Letter {
    /// The client-made id (the MSGID), also bound in the [`context`].
    pub id: String,
    /// When it was written (Unix seconds).
    pub at: i64,
    /// Who wrote it.
    pub from: From,
    /// The text.
    #[serde(default)]
    pub text: String,
    /// References to books, quotes and places (at most [`MAX_ATTACHMENTS`]), each an
    /// object with a `type`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Value>,
    /// Written by a program, not a person (automatic letters, Phase 55).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
    /// A library's reply written by its admin (decision 17): not automatic.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_person: bool,
    /// The id of the letter this one answers, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// A part of the letter it answers (`reply_to`), quoted by the writer (at most
    /// [`MAX_QUOTE_CHARS`]; V3 Phase 53.2): shown above the text. An older build keeps
    /// it among [`Letter::extra`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// Fields of a later build, kept.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Letter {
    /// Checks the bounds: a valid id, a name and a text within their lengths, at most
    /// [`MAX_ATTACHMENTS`] objects with a `type`, a valid `reply_to`, a `quote` within
    /// [`MAX_QUOTE_CHARS`] and only with a `reply_to`.
    pub fn check(&self) -> Result<(), MailError> {
        if !valid_letter_id(&self.id) {
            return Err(MailError::Format("id"));
        }
        if self.from.name.chars().count() > MAX_NAME_CHARS {
            return Err(MailError::Format("name"));
        }
        if self.text.chars().count() > MAX_TEXT_CHARS {
            return Err(MailError::Format("text"));
        }
        if self.attachments.len() > MAX_ATTACHMENTS
            || !(self.attachments.iter()).all(|a| a.get("type").and_then(Value::as_str).is_some())
        {
            return Err(MailError::Format("attachments"));
        }
        if self
            .reply_to
            .as_deref()
            .is_some_and(|id| !valid_letter_id(id))
        {
            return Err(MailError::Format("reply_to"));
        }
        if self
            .quote
            .as_deref()
            .is_some_and(|q| q.chars().count() > MAX_QUOTE_CHARS || self.reply_to.is_none())
        {
            return Err(MailError::Format("quote"));
        }
        Ok(())
    }

    /// The letter's plaintext: `[1]` ‖ compact JSON, [`pad`]ded.
    pub fn encode(&self) -> Vec<u8> {
        let mut plain = vec![LETTER_VERSION];
        plain.extend(serde_json::to_vec(self).expect("serializable"));
        pad(&plain)
    }

    /// Parses and checks a letter's plaintext.
    pub fn decode(padded: &[u8]) -> Result<Self, MailError> {
        let plain = unpad(padded).map_err(|_| MailError::Format("padding"))?;
        let letter: Letter = match plain.split_first() {
            Some((&LETTER_VERSION, json)) => {
                serde_json::from_slice(json).map_err(|_| MailError::Format("json"))?
            }
            _ => return Err(MailError::Format("version")),
        };
        letter.check()?;
        Ok(letter)
    }
}

/// Who writes a letter to whom: the public ids bound in its [`context`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Envelope<'a> {
    /// The sender's public id (an account's, or a library's for its reply).
    pub sender: &'a [u8; ID_LEN],
    /// The recipient's public id (an account's, or a library's for a letter to it).
    pub recipient: &'a [u8; ID_LEN],
}

/// Seals `letter` (checked first) from `sender` to the public mail key `recipient` of
/// generation `generation`; `ephemeral` is a fresh random seed of this call alone.
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
/// use shelfgauge_core::crypto::MailKey;
/// use shelfgauge_core::mail::{open, seal, Envelope, From, Letter};
///
/// let (olga, ivan) = (MailKey::from_seed([1; 32]), MailKey::from_seed([2; 32]));
/// let letter = Letter {
///     id: "l1".into(),
///     at: 1,
///     from: From { name: "Olga".into(), extra: BTreeMap::new() },
///     text: "Have you read it?".into(),
///     attachments: vec![],
///     auto: false,
///     by_person: false,
///     reply_to: None,
///     quote: None,
///     extra: BTreeMap::new(),
/// };
/// let envelope = Envelope { sender: &[3; 16], recipient: &[4; 16] };
/// let sealed = seal(&olga, &ivan.public(), 1, &envelope, &letter, [5; 32]).unwrap();
/// assert_eq!(open(&ivan, &olga.public(), &envelope, "l1", &sealed).unwrap(), letter);
/// // Not under another id.
/// assert!(open(&ivan, &olga.public(), &envelope, "l2", &sealed).is_err());
/// ```
pub fn seal(
    sender: &MailKey,
    recipient: &[u8; PUBLIC_KEY_LEN],
    generation: u32,
    envelope: &Envelope<'_>,
    letter: &Letter,
    ephemeral: [u8; SEED_LEN],
) -> Result<Vec<u8>, MailError> {
    letter.check()?;
    let context = context(envelope.sender, envelope.recipient, &letter.id)?;
    Ok(crypto::seal_letter(
        sender,
        recipient,
        generation,
        MailLabel::Letter,
        &context,
        &letter.encode(),
        ephemeral,
    )?)
}

/// Opens the letter `sealed` with the id `letter_id` (as the hub stored it) from the
/// holder of the public mail key `sender`, with the recipient's mail key `key` of the
/// generation the letter names ([`crypto::sealed_key_id`]); the letter inside must
/// carry the same id.
pub fn open(
    key: &MailKey,
    sender: &[u8; PUBLIC_KEY_LEN],
    envelope: &Envelope<'_>,
    letter_id: &str,
    sealed: &[u8],
) -> Result<Letter, MailError> {
    let context = context(envelope.sender, envelope.recipient, letter_id)?;
    let plain = crypto::open_letter(key, sender, MailLabel::Letter, &context, sealed)?;
    let letter = Letter::decode(&plain)?;
    if letter.id != letter_id {
        return Err(MailError::Format("id"));
    }
    Ok(letter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn letter(id: &str) -> Letter {
        Letter {
            id: id.into(),
            at: 1_765_000_000,
            from: From {
                name: "Olga".into(),
                extra: BTreeMap::new(),
            },
            text: "See this".into(),
            attachments: vec![json!({"type": "quote", "text": "x", "place": "p1"})],
            auto: false,
            by_person: false,
            reply_to: None,
            quote: None,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn a_letter_opens_only_between_its_two_keys_and_ids() {
        let (olga, ivan, eve) = (
            MailKey::from_seed([1; 32]),
            MailKey::from_seed([2; 32]),
            MailKey::from_seed([9; 32]),
        );
        let (a, b, c) = ([1; 16], [2; 16], [3; 16]);
        let env = Envelope {
            sender: &a,
            recipient: &b,
        };
        let sealed = seal(&olga, &ivan.public(), 4, &env, &letter("l1"), [5; 32]).unwrap();
        assert_eq!(crypto::sealed_key_id(&sealed), Ok(4));
        assert_eq!(
            open(&ivan, &olga.public(), &env, "l1", &sealed).unwrap(),
            letter("l1")
        );
        // Another sender key, another stamped sender, another recipient id: no.
        assert!(open(&ivan, &eve.public(), &env, "l1", &sealed).is_err());
        let forged = Envelope {
            sender: &c,
            recipient: &b,
        };
        assert!(open(&ivan, &olga.public(), &forged, "l1", &sealed).is_err());
        let elsewhere = Envelope {
            sender: &a,
            recipient: &c,
        };
        assert!(open(&ivan, &olga.public(), &elsewhere, "l1", &sealed).is_err());
        // The other side cannot open its own letter with the roles turned.
        assert!(open(&olga, &ivan.public(), &env, "l1", &sealed).is_err());
    }

    #[test]
    fn the_mail_key_is_not_the_personal_key_as_a_seed() {
        // Distinct from a mail key made from the personal key's bytes directly, and
        // from the other kinds made from the same bytes (S33).
        let personal = [7; 32];
        let mail = mail_key(&personal).public();
        assert_ne!(mail, MailKey::from_seed(personal).public());
        assert_ne!(mail, crypto::SealKey::from_seed(personal).public());
        assert_eq!(mail_key(&personal).seed(), &mail_seed(&personal));
    }

    #[test]
    fn bounds_are_checked() {
        let mut l = letter("l1");
        l.text = "x".repeat(MAX_TEXT_CHARS + 1);
        assert_eq!(l.check(), Err(MailError::Format("text")));
        let mut l = letter("l1");
        l.from.name = "n".repeat(MAX_NAME_CHARS + 1);
        assert_eq!(l.check(), Err(MailError::Format("name")));
        let mut l = letter("l1");
        l.attachments = vec![json!({"type": "book"}); MAX_ATTACHMENTS + 1];
        assert_eq!(l.check(), Err(MailError::Format("attachments")));
        let mut l = letter("l1");
        l.attachments = vec![json!({"text": "no type"})];
        assert_eq!(l.check(), Err(MailError::Format("attachments")));
        let mut l = letter("l1");
        l.reply_to = Some("a/b".into());
        assert_eq!(l.check(), Err(MailError::Format("reply_to")));
        // A quote: within its bound, and only of a letter it answers.
        let mut l = letter("l1");
        l.quote = Some("q".into());
        assert_eq!(l.check(), Err(MailError::Format("quote")));
        l.reply_to = Some("l0".into());
        assert_eq!(l.check(), Ok(()));
        l.quote = Some("q".repeat(MAX_QUOTE_CHARS + 1));
        assert_eq!(l.check(), Err(MailError::Format("quote")));
        assert_eq!(
            letter(&"x".repeat(65)).check(),
            Err(MailError::Format("id"))
        );
    }

    #[test]
    fn unknown_fields_and_attachment_types_are_kept() {
        let mut l = letter("l1");
        l.attachments = vec![json!({"type": "film", "title": "later"})];
        l.extra.insert("mood".into(), json!("calm"));
        l.from.extra.insert("pronouns".into(), json!("they"));
        let back = Letter::decode(&l.encode()).unwrap();
        assert_eq!(back, l);
        // Flags off are not written.
        let text = String::from_utf8(unpad(&letter("l1").encode()).unwrap()[1..].to_vec()).unwrap();
        assert!(
            !text.contains("auto") && !text.contains("by_person") && !text.contains("\"quote\":"),
            "{text}"
        );
        // A quote goes through; to an older build it is a kept unknown field.
        let mut q = letter("l2");
        q.reply_to = Some("l1".into());
        q.quote = Some("Have you read it?".into());
        assert_eq!(Letter::decode(&q.encode()).unwrap(), q);
        let json = serde_json::to_value(&q).unwrap();
        assert_eq!(json["quote"], "Have you read it?");
    }

    #[test]
    fn other_versions_are_refused() {
        let mut plain = vec![2];
        plain.extend(serde_json::to_vec(&letter("l1")).unwrap());
        assert_eq!(
            Letter::decode(&pad(&plain)),
            Err(MailError::Format("version"))
        );
    }
}
