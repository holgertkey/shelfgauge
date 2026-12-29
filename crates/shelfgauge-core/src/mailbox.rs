//! Records in a library's mailbox on the hub (V3 Phase 49, concept section 4): what
//! someone outside a library writes to it, sealed to the library's seal key.
//!
//! The hub puts the sender on a record (the *stamp*: the account of the device token
//! that wrote it) and keeps one record per client-made id and library (the id is
//! Fidonet's MSGID: a resend writes nothing twice). Neither is worth anything by itself
//! against a copied record: so every record is sealed with a [`context`] binding the
//! library, the stamped sender and the record id, and the library opens it with the
//! context built from the hub's stamp. A record copied and written again by another
//! account, under another id or to another library does not open.
//!
//! Kinds (each its own [`SealLabel`]): `access_request` (Phase 50) and `book_request`
//! (Phase 52: a person granted access asks for a book, S15); `cover_request` from
//! outsiders later. A `letter` (Phase 53) lies in the mailbox too, sealed as a letter
//! ([`crate::mail`]).

use crate::crypto::{self, CryptoError, PUBLIC_KEY_LEN, SEED_LEN, SealKey, SealLabel};

/// The kind of a request for access to a library's catalog.
pub const ACCESS_REQUEST: &str = "access_request";

/// The kind of a request for a book from a library's audience catalog (V3 Phase 52).
pub const BOOK_REQUEST: &str = "book_request";

/// The kind of a letter to a library (V3 Phase 53): written through the hub's mail
/// route, sealed to the library's *mail* key in Auth mode ([`crate::mail`]), not with
/// [`seal`].
pub const LETTER: &str = "letter";

/// The kinds written as requests (`POST /api/mailbox`) and sealed with [`seal`]
/// (*strict for now*: requests for covers from outsiders come later). A mailbox also
/// holds [`LETTER`]s.
pub const KINDS: &[&str] = &[ACCESS_REQUEST, BOOK_REQUEST];

/// The length of a library's or an account's public id.
pub const ID_LEN: usize = 16;

/// The longest record id.
pub const MAX_RECORD_ID: usize = 128;

/// Whether `id` is a valid record id: 1 to [`MAX_RECORD_ID`] characters of
/// `A-Z a-z 0-9 _ -` (as every record id on the hub).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::mailbox::valid_record_id;
///
/// assert!(valid_record_id("Vb3-x_9"));
/// assert!(!valid_record_id(""));
/// assert!(!valid_record_id("a/b"));
/// ```
pub fn valid_record_id(id: &str) -> bool {
    (1..=MAX_RECORD_ID).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The seal label of a mailbox record of `kind`, if the mailbox takes it.
pub fn label(kind: &str) -> Option<SealLabel> {
    match kind {
        ACCESS_REQUEST => Some(SealLabel::AccessRequest),
        BOOK_REQUEST => Some(SealLabel::BookRequest),
        _ => None,
    }
}

/// Why a mailbox record cannot be sealed or opened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailboxError {
    /// A kind the mailbox does not take.
    #[error("not a kind of the mailbox")]
    Kind,
    /// A record id that is not valid ([`valid_record_id`]).
    #[error("not a valid record id")]
    RecordId,
    /// The sealing failed or the record does not open (another library, sender, id or
    /// key; or not a sealed record).
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

/// The context a mailbox record is sealed with: the library's public id, the sender
/// account's public id (as the hub stamps it) and the record id, in this order (both
/// ids of fixed length, so the bytes are unambiguous).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::mailbox::context;
///
/// let ctx = context(&[1; 16], &[2; 16], "r1").unwrap();
/// assert_eq!(ctx.len(), 16 + 16 + 2);
/// assert!(context(&[1; 16], &[2; 16], "").is_err());
/// ```
pub fn context(
    library: &[u8; ID_LEN],
    sender: &[u8; ID_LEN],
    record_id: &str,
) -> Result<Vec<u8>, MailboxError> {
    if !valid_record_id(record_id) {
        return Err(MailboxError::RecordId);
    }
    let mut context = Vec::with_capacity(2 * ID_LEN + record_id.len());
    context.extend_from_slice(library);
    context.extend_from_slice(sender);
    context.extend_from_slice(record_id.as_bytes());
    Ok(context)
}

/// Where a mailbox record goes and who writes it. Between hubs (V3 Phase 58.1) both ids
/// are network ids ([`network_id`](crate::network::network_id)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Envelope<'a> {
    /// The record's kind (one of [`KINDS`]).
    pub kind: &'a str,
    /// The library's public id.
    pub library: &'a [u8; ID_LEN],
    /// The sender account's public id.
    pub sender: &'a [u8; ID_LEN],
    /// The record's client-made id.
    pub record_id: &'a str,
    /// Whether the two are on different hubs.
    pub between_hubs: bool,
}

impl Envelope<'_> {
    fn label_and_context(&self) -> Result<(SealLabel, Vec<u8>), MailboxError> {
        let label = label(self.kind).ok_or(MailboxError::Kind)?;
        let within = context(self.library, self.sender, self.record_id)?;
        let context = match self.between_hubs {
            true => crate::network::context(self.library, self.sender, self.record_id),
            false => within,
        };
        Ok((label, context))
    }
}

/// Seals `plaintext` as the mailbox record `envelope` to the library's public seal key
/// `recipient` of generation `generation`; `ephemeral` is a fresh random seed of this
/// call alone.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::SealKey;
/// use shelfgauge_core::mailbox::{open, seal, Envelope, ACCESS_REQUEST};
///
/// let library = SealKey::from_seed([1; 32]);
/// let envelope = Envelope {
///     kind: ACCESS_REQUEST,
///     library: &[3; 16],
///     sender: &[4; 16],
///     record_id: "r1",
///     between_hubs: false,
/// };
/// let sealed = seal(&library.public(), 1, &envelope, b"may I?", [2; 32]).unwrap();
/// assert_eq!(open(&library, &envelope, &sealed).unwrap(), b"may I?");
/// // Stamped with another sender, it does not open.
/// let forged = Envelope { sender: &[5; 16], ..envelope };
/// assert!(open(&library, &forged, &sealed).is_err());
/// ```
pub fn seal(
    recipient: &[u8; PUBLIC_KEY_LEN],
    generation: u32,
    envelope: &Envelope<'_>,
    plaintext: &[u8],
    ephemeral: [u8; SEED_LEN],
) -> Result<Vec<u8>, MailboxError> {
    let (label, context) = envelope.label_and_context()?;
    Ok(crypto::seal(
        recipient, generation, label, &context, plaintext, ephemeral,
    )?)
}

/// Opens the mailbox record `sealed` of `envelope` (the sender as the hub stamped it)
/// with the library's seal key of the generation the record names
/// ([`crypto::sealed_key_id`]).
pub fn open(
    key: &SealKey,
    envelope: &Envelope<'_>,
    sealed: &[u8],
) -> Result<Vec<u8>, MailboxError> {
    let (label, context) = envelope.label_and_context()?;
    Ok(crypto::open(key, label, &context, sealed)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope<'a>(library: &'a [u8; 16], sender: &'a [u8; 16], id: &'a str) -> Envelope<'a> {
        Envelope {
            kind: ACCESS_REQUEST,
            library,
            sender,
            record_id: id,
            between_hubs: false,
        }
    }

    #[test]
    fn a_record_opens_only_with_its_library_sender_and_id() {
        let key = SealKey::from_seed([9; 32]);
        let (library, sender) = ([1; 16], [2; 16]);
        let sealed = seal(
            &key.public(),
            7,
            &envelope(&library, &sender, "a"),
            b"x",
            [3; 32],
        )
        .unwrap();
        assert_eq!(crypto::sealed_key_id(&sealed), Ok(7));
        assert_eq!(
            open(&key, &envelope(&library, &sender, "a"), &sealed).unwrap(),
            b"x"
        );
        for other in [
            envelope(&[8; 16], &sender, "a"),
            envelope(&library, &[8; 16], "a"),
            envelope(&library, &sender, "b"),
            // Within a hub it is no record between hubs with the same ids.
            Envelope {
                between_hubs: true,
                ..envelope(&library, &sender, "a")
            },
        ] {
            assert!(open(&key, &other, &sealed).is_err());
        }
        // Another kind is another label.
        let unknown = Envelope {
            kind: "letter",
            ..envelope(&library, &sender, "a")
        };
        assert_eq!(open(&key, &unknown, &sealed), Err(MailboxError::Kind));
        // Another key does not open it.
        let other = SealKey::from_seed([10; 32]);
        assert!(open(&other, &envelope(&library, &sender, "a"), &sealed).is_err());
    }

    #[test]
    fn record_ids_are_restricted() {
        assert!(valid_record_id(&"a".repeat(MAX_RECORD_ID)));
        assert!(!valid_record_id(&"a".repeat(MAX_RECORD_ID + 1)));
        assert!(!valid_record_id("a b"));
        assert_eq!(
            context(&[0; 16], &[0; 16], "a b"),
            Err(MailboxError::RecordId)
        );
    }
}
