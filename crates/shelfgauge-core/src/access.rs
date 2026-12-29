//! Access to another library's catalog (V3 Phase 50, concept section 4): the request a
//! person writes into a library's mailbox, the library's answer, and what it sends
//! later under the grant key. Both sides use these formats: the library (Rust) and the
//! hub's reader app (through the WASM binding).
//!
//! - **The request** ([`Request`]): the public half of a one-time X25519 key made for
//!   this request alone, the reply token's bearer text (the hub got its SHA-256 as the
//!   mailbox record's `reply`), the person's display name and an optional short
//!   message. Encoded as `[version u8 = 1]` ‖ compact JSON, [`pad`]ded, then sealed as
//!   a mailbox record of kind `access_request` ([`mailbox::seal`]: the context binds
//!   the library, the stamped sender and the record id). The requester's address is
//!   the hub's stamp, never a field of the request.
//! - **The answer** ([`Answer`]): `granted` with a [`Grant`] or `declined`, sealed by
//!   HPKE (label `grant`, `key_id` 0) to the one-time key with the request's own
//!   context, and written into the requester's account through the reply token (an
//!   `inbox` record). A block answers `declined`.
//! - **Later messages** ([`Message`]) under the grant key: `[2][nonce 12][ciphertext +
//!   tag]`, AES-256-GCM over the [`pad`]ded JSON, the associated data `"sg-grant"` ‖
//!   2 ‖ 0 ‖ the library's id ‖ the requester's id. Each carries a counter `n` per
//!   grant: a reader acts only on a higher one than it has, so a record the hub plays
//!   back again changes nothing. Kinds: `removed` (Phase 50), `audience_key` (a new
//!   audience key generation, Phase 51); `receipt` and `lent_book` (Phase 52), which
//!   answer one [`BookRequest`] each and are matched to it by its id instead of by
//!   `n` (an answer to an older request may arrive after a newer message).
//! - **A request for a book** ([`BookRequest`], V3 Phase 52): the audience catalog's
//!   book id, sealed as a mailbox record of kind `book_request` to the library (S15),
//!   bound like an access request. It carries no token: the answer goes through the
//!   grant's reply token, and a read token in it would tie the read token to the
//!   account for the hub.
//!
//! The first byte tells an answer (1, the sealed format's version) from a later
//! message (2) ([`form`]); the requester's home library, which sees the `inbox`
//! records, learns no more from it than from the timing.
//!
//! As everywhere in this crate the caller supplies the randomness: the one-time seed,
//! the ephemeral seed of a seal, the grant key, tokens and nonces. Never logged: any of
//! them, the message, the name.

use std::collections::BTreeMap;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::crypto::{
    self, CryptoError, PUBLIC_KEY_LEN, SEALED_VERSION, SEED_LEN, SealKey, SealLabel,
};
use crate::mailbox::{self, ACCESS_REQUEST, BOOK_REQUEST, Envelope, ID_LEN, MailboxError};
use crate::publication::{NONCE_LEN, TAG_LEN, pad, unpad};

/// The version byte of a request's plaintext.
pub const REQUEST_VERSION: u8 = 1;

/// The version byte of an answer's plaintext.
pub const ANSWER_VERSION: u8 = 1;

/// The version byte of a later message (also its first byte on the hub).
pub const MESSAGE_VERSION: u8 = 2;

/// The length of a grant key.
pub const GRANT_KEY_LEN: usize = 32;

/// The length of a token's random bytes (a reply or read token).
pub const TOKEN_LEN: usize = 32;

/// The most characters of the name in a request.
pub const MAX_NAME_CHARS: usize = 64;

/// The most characters of a request's message.
pub const MAX_MESSAGE_CHARS: usize = 300;

/// The answer that grants access.
pub const GRANTED: &str = "granted";

/// The answer that declines (also a block's).
pub const DECLINED: &str = "declined";

/// The kind of the message that tells a person their access was removed.
pub const REMOVED: &str = "removed";

/// The kinds of later messages.
pub const MESSAGE_KINDS: &[&str] = &[REMOVED, AUDIENCE_KEY, RECEIPT, LENT_BOOK];

/// The message kind that tells a person the library took up their book request or
/// cannot share the book (V3 Phase 52).
pub const RECEIPT: &str = "receipt";

/// The message kind with a shared copy of a book (V3 Phase 52).
pub const LENT_BOOK: &str = "lent_book";

/// A receipt's state: the library took the request up and is sending the book.
pub const SEEN: &str = "seen";

/// A receipt's state: the library cannot share the book (with a reason).
pub const REFUSED: &str = "refused";

/// The reasons a library cannot share a book: `off` (it shares no books now),
/// `not-allowed` (the person has the catalog only, V3 Phase 56.4; an admin may allow
/// books later), `closed` (the book is not shown to other libraries now), `limit` (the person's
/// books of the day), `drm`, `quota`, `too-large`, `missing` (no such book any more),
/// `failed`.
pub const SHARE_REFUSALS: [&str; 9] = [
    "off",
    "not-allowed",
    "closed",
    "limit",
    "drm",
    "quota",
    "too-large",
    "missing",
    "failed",
];

/// The version byte of a book request's plaintext.
pub const BOOK_REQUEST_VERSION: u8 = 1;

/// The most characters of a shared book's title or authors in a `lent_book` message
/// (longer ones are cut by the library).
pub const MAX_BOOK_TEXT_CHARS: usize = 300;

/// The longest content key (a file's 16-byte hash, a zip entry's 12 bytes).
pub const MAX_CONTENT_KEY_LEN: usize = 64;

/// The message kind carrying a new audience key generation (V3 Phase 51).
pub const AUDIENCE_KEY: &str = "audience_key";

/// The length of an audience key.
pub const AUDIENCE_KEY_LEN: usize = 32;

/// The most audience key generations a grant carries.
pub const MAX_AUDIENCE_KEYS: usize = 4;

/// What the largest request, answer or message sealed may take, in bytes (a shared book
/// with the longest title and authors): a hub must take records of this size.
pub const MAX_RECORD_LEN: usize = 3072;

/// Why a request, an answer or a message is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccessError {
    /// Not of a known version, not its JSON, or a field out of its bounds.
    #[error("not an access record of this version: {0}")]
    Format(&'static str),
    /// The mailbox refused the envelope (a bad record id).
    #[error(transparent)]
    Mailbox(#[from] MailboxError),
    /// Sealing failed, or it does not open (another key, library, person or id).
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// A later message that does not open under this grant key.
    #[error("the message does not open")]
    Open,
}

/// The form of an `inbox` record from a lending library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// The answer to a request, sealed to its one-time key.
    Answer,
    /// A later message under a grant key.
    Message,
}

/// The form of `data` by its first byte; `None` for anything else (a letter of a later
/// phase, junk).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::access::{form, Form};
///
/// assert_eq!(form(&[2, 0]), Some(Form::Message));
/// assert_eq!(form(&[9]), None);
/// ```
pub fn form(data: &[u8]) -> Option<Form> {
    match data.first() {
        Some(&SEALED_VERSION) => Some(Form::Answer),
        Some(&MESSAGE_VERSION) => Some(Form::Message),
        _ => None,
    }
}

/// A token's bearer text: base64url (no padding) of its random bytes.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::access::token_text;
///
/// assert_eq!(token_text(&[0; 32]).len(), 43);
/// ```
pub fn token_text(bytes: &[u8; TOKEN_LEN]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The SHA-256 of a token's bearer text exactly as sent: what the hub keeps of it.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::access::{token_hash, token_text};
///
/// let text = token_text(&[7; 32]);
/// assert_eq!(token_hash(&text).len(), 32);
/// assert_ne!(token_hash(&text), token_hash("other"));
/// ```
pub fn token_hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn decode_exact<const N: usize>(text: &str, what: &'static str) -> Result<[u8; N], AccessError> {
    URL_SAFE_NO_PAD
        .decode(text)
        .ok()
        .and_then(|bytes| <[u8; N]>::try_from(bytes).ok())
        .ok_or(AccessError::Format(what))
}

fn json_record<T: Serialize>(version: u8, value: &T) -> Vec<u8> {
    let mut plain = vec![version];
    plain.extend(serde_json::to_vec(value).expect("serializable"));
    pad(&plain)
}

fn read_record<T: for<'de> Deserialize<'de>>(
    version: u8,
    padded: &[u8],
    what: &'static str,
) -> Result<T, AccessError> {
    let plain = unpad(padded).map_err(|_| AccessError::Format(what))?;
    match plain.split_first() {
        Some((&v, json)) if v == version => {
            serde_json::from_slice(json).map_err(|_| AccessError::Format(what))
        }
        _ => Err(AccessError::Format(what)),
    }
}

/// A request for access to a library's catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// The one-time X25519 public key (base64url) the answer is sealed to.
    pub one_time: String,
    /// The reply token's bearer text.
    pub reply: String,
    /// The person's display name (at most [`MAX_NAME_CHARS`]).
    pub name: String,
    /// Who they are, in their own words (at most [`MAX_MESSAGE_CHARS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Request {
    /// A request with the one-time public key `one_time`, the reply token's bearer text
    /// `reply`, `name` and `message`.
    pub fn new(
        one_time: &[u8; PUBLIC_KEY_LEN],
        reply: &str,
        name: &str,
        message: Option<&str>,
    ) -> Self {
        Request {
            one_time: URL_SAFE_NO_PAD.encode(one_time),
            reply: reply.to_owned(),
            name: name.to_owned(),
            message: message.filter(|m| !m.trim().is_empty()).map(str::to_owned),
        }
    }

    /// The one-time public key.
    pub fn one_time_key(&self) -> Result<[u8; PUBLIC_KEY_LEN], AccessError> {
        decode_exact(&self.one_time, "one_time")
    }

    /// Checks the bounds: a 32-byte one-time key, a reply token of [`TOKEN_LEN`] bytes,
    /// a name of 1 to [`MAX_NAME_CHARS`] characters, a message of at most
    /// [`MAX_MESSAGE_CHARS`].
    pub fn check(&self) -> Result<(), AccessError> {
        self.one_time_key()?;
        decode_exact::<TOKEN_LEN>(&self.reply, "reply")?;
        let name = self.name.chars().count();
        if name == 0 || name > MAX_NAME_CHARS {
            return Err(AccessError::Format("name"));
        }
        if (self.message.as_ref()).is_some_and(|m| m.chars().count() > MAX_MESSAGE_CHARS) {
            return Err(AccessError::Format("message"));
        }
        Ok(())
    }
}

/// The ids a request and its answer are bound to: the library, the requester's account
/// (as the hub stamps it) and the request's record id. Between hubs (V3 Phase 58.1) the
/// first two are network ids ([`network_id`](crate::network::network_id)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding<'a> {
    /// The library's public id.
    pub library: &'a [u8; ID_LEN],
    /// The requester's account public id.
    pub requester: &'a [u8; ID_LEN],
    /// The request's record id in the library's mailbox.
    pub request_id: &'a str,
    /// Whether the two are on different hubs.
    pub between_hubs: bool,
}

/// The two ends of a grant: the library and the person with access (their public ids;
/// between hubs their network ids).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ends<'a> {
    /// The library.
    pub library: &'a [u8; ID_LEN],
    /// The person's account.
    pub requester: &'a [u8; ID_LEN],
    /// Whether the two are on different hubs.
    pub between_hubs: bool,
}

impl<'a> Ends<'a> {
    /// The binding of request `request_id` between the two.
    pub fn about(&self, request_id: &'a str) -> Binding<'a> {
        Binding {
            library: self.library,
            requester: self.requester,
            request_id,
            between_hubs: self.between_hubs,
        }
    }
}

impl<'a> Binding<'a> {
    /// The two ends, without the request.
    pub fn ends(&self) -> Ends<'a> {
        Ends {
            library: self.library,
            requester: self.requester,
            between_hubs: self.between_hubs,
        }
    }

    /// The context an answer is sealed in: that of its request.
    fn answer_context(&self) -> Result<Vec<u8>, AccessError> {
        let within = mailbox::context(self.library, self.requester, self.request_id)?;
        Ok(match self.between_hubs {
            true => crate::network::context(self.library, self.requester, self.request_id),
            false => within,
        })
    }

    fn envelope(&self) -> Envelope<'_> {
        self.envelope_of(ACCESS_REQUEST)
    }

    fn envelope_of<'k>(&'k self, kind: &'k str) -> Envelope<'k> {
        Envelope {
            kind,
            library: self.library,
            sender: self.requester,
            record_id: self.request_id,
            between_hubs: self.between_hubs,
        }
    }
}

/// Seals `request` (checked first) to the library's seal key `library_key` of
/// `generation`, as the mailbox record `binding`; `ephemeral` is a fresh random seed.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::access::{open_request, seal_request, token_text, Binding, Request};
/// use shelfgauge_core::crypto::SealKey;
///
/// let library = SealKey::from_seed([1; 32]);
/// let one_time = SealKey::from_seed([2; 32]);
/// let binding = Binding { library: &[3; 16], requester: &[4; 16], request_id: "r1", between_hubs: false };
/// let request = Request::new(&one_time.public(), &token_text(&[5; 32]), "Olga", Some("Hi"));
/// let sealed = seal_request(&library.public(), 1, &binding, &request, [6; 32]).unwrap();
/// assert_eq!(open_request(&library, &binding, &sealed).unwrap(), request);
/// ```
pub fn seal_request(
    library_key: &[u8; PUBLIC_KEY_LEN],
    generation: u32,
    binding: &Binding<'_>,
    request: &Request,
    ephemeral: [u8; SEED_LEN],
) -> Result<Vec<u8>, AccessError> {
    request.check()?;
    let plain = json_record(REQUEST_VERSION, request);
    Ok(mailbox::seal(
        library_key,
        generation,
        &binding.envelope(),
        &plain,
        ephemeral,
    )?)
}

/// Opens the request `sealed` of `binding` (the sender as the hub stamped it) with the
/// library's seal key of the generation it names, and checks its bounds.
pub fn open_request(
    key: &SealKey,
    binding: &Binding<'_>,
    sealed: &[u8],
) -> Result<Request, AccessError> {
    let plain = mailbox::open(key, &binding.envelope(), sealed)?;
    read_plain_request(&plain)
}

/// Reads a request from its opened (padded) plaintext, as the library keeps it after
/// [`mailbox::open`].
pub fn read_plain_request(plain: &[u8]) -> Result<Request, AccessError> {
    let request: Request = read_record(REQUEST_VERSION, plain, "request")?;
    request.check()?;
    Ok(request)
}

/// One generation of a library's audience key (V3 Phase 51): the key its audience
/// catalog's key is sealed under ([`AUDIENCE_CATALOG_KEY_KIND`]), sent in a grant and
/// in `audience_key` messages.
///
/// [`AUDIENCE_CATALOG_KEY_KIND`]: crate::catalog::AUDIENCE_CATALOG_KEY_KIND
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudienceKey {
    /// The generation (from 1).
    pub key_id: u32,
    /// The key (base64url of [`AUDIENCE_KEY_LEN`] bytes).
    pub key: String,
}

impl std::fmt::Debug for AudienceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AudienceKey({}, ..)", self.key_id)
    }
}

impl AudienceKey {
    /// Generation `key_id` with the key `key`.
    pub fn new(key_id: u32, key: &[u8; AUDIENCE_KEY_LEN]) -> Self {
        AudienceKey {
            key_id,
            key: URL_SAFE_NO_PAD.encode(key),
        }
    }

    /// The key's bytes.
    pub fn bytes(&self) -> Result<[u8; AUDIENCE_KEY_LEN], AccessError> {
        decode_exact(&self.key, "audience key")
    }

    /// Checks the policy: a generation from 1 and a key of [`AUDIENCE_KEY_LEN`] bytes.
    pub fn check(&self) -> Result<(), AccessError> {
        if self.key_id == 0 {
            return Err(AccessError::Format("audience key"));
        }
        self.bytes().map(|_| ())
    }
}

/// What a grant gives: the grant key, the read token, the audience key generations
/// and (later) the library's rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// The grant key (base64url of [`GRANT_KEY_LEN`] bytes).
    pub grant_key: String,
    /// The read token's bearer text.
    pub read_token: String,
    /// The audience key generations the library uses (V3 Phase 51): the current one,
    /// and one being sent to everyone granted while the library changes it. Empty
    /// while the library has none.
    #[serde(default)]
    pub audience: Vec<AudienceKey>,
    /// The library's rules for this grant (empty until Phase 52).
    #[serde(default)]
    pub rules: BTreeMap<String, Value>,
    /// A pattern the grant was given to; always `None` (*strict for now*, S9).
    #[serde(default)]
    pub pattern: Option<String>,
}

impl Grant {
    /// A grant of `grant_key`, the read token `read_token` (bearer text) and the
    /// audience key generations `audience`.
    pub fn new(
        grant_key: &[u8; GRANT_KEY_LEN],
        read_token: &str,
        audience: Vec<AudienceKey>,
    ) -> Self {
        Grant {
            grant_key: URL_SAFE_NO_PAD.encode(grant_key),
            read_token: read_token.to_owned(),
            audience,
            rules: BTreeMap::new(),
            pattern: None,
        }
    }

    /// The grant key's bytes.
    pub fn key(&self) -> Result<[u8; GRANT_KEY_LEN], AccessError> {
        decode_exact(&self.grant_key, "grant_key")
    }
}

/// A library's answer to a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// [`GRANTED`] or [`DECLINED`].
    pub answer: String,
    /// When it was answered (Unix seconds).
    pub at: i64,
    /// What a grant gives; only with [`GRANTED`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<Grant>,
}

impl Answer {
    /// Checks the policy: `granted` with a grant (a 32-byte key, a token, no pattern),
    /// `declined` without one.
    pub fn check(&self) -> Result<(), AccessError> {
        match (self.answer.as_str(), &self.grant) {
            (GRANTED, Some(grant)) => {
                grant.key()?;
                decode_exact::<TOKEN_LEN>(&grant.read_token, "read_token")?;
                if grant.pattern.is_some() {
                    return Err(AccessError::Format("pattern"));
                }
                if grant.audience.len() > MAX_AUDIENCE_KEYS {
                    return Err(AccessError::Format("audience"));
                }
                grant.audience.iter().try_for_each(AudienceKey::check)
            }
            (DECLINED, None) => Ok(()),
            _ => Err(AccessError::Format("answer")),
        }
    }
}

/// Seals `answer` (checked first) to the request's one-time key `one_time`, bound to
/// the request `binding`; `ephemeral` is a fresh random seed.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::access::{open_answer, seal_answer, Answer, Binding, DECLINED};
/// use shelfgauge_core::crypto::SealKey;
///
/// let one_time = SealKey::from_seed([2; 32]);
/// let binding = Binding { library: &[3; 16], requester: &[4; 16], request_id: "r1", between_hubs: false };
/// let answer = Answer { answer: DECLINED.into(), at: 1, grant: None };
/// let sealed = seal_answer(&one_time.public(), &binding, &answer, [6; 32]).unwrap();
/// assert_eq!(open_answer(&one_time, &binding, &sealed).unwrap(), answer);
/// ```
pub fn seal_answer(
    one_time: &[u8; PUBLIC_KEY_LEN],
    binding: &Binding<'_>,
    answer: &Answer,
    ephemeral: [u8; SEED_LEN],
) -> Result<Vec<u8>, AccessError> {
    answer.check()?;
    let context = binding.answer_context()?;
    let plain = json_record(ANSWER_VERSION, answer);
    Ok(crypto::seal(
        one_time,
        0,
        SealLabel::Grant,
        &context,
        &plain,
        ephemeral,
    )?)
}

/// Opens the answer `sealed` to the request `binding` with its one-time key.
pub fn open_answer(
    one_time: &SealKey,
    binding: &Binding<'_>,
    sealed: &[u8],
) -> Result<Answer, AccessError> {
    let context = binding.answer_context()?;
    let plain = crypto::open(one_time, SealLabel::Grant, &context, sealed)?;
    let answer: Answer = read_record(ANSWER_VERSION, &plain, "answer")?;
    answer.check()?;
    Ok(answer)
}

/// A request for a book of a library's audience catalog (V3 Phase 52).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookRequest {
    /// The audience catalog's book id, 32 lowercase hex digits.
    pub book: String,
    /// When it was asked (Unix seconds).
    pub at: i64,
}

impl BookRequest {
    /// Checks the bounds: a book id of 16 bytes in lowercase hex.
    pub fn check(&self) -> Result<(), AccessError> {
        if is_hex_id(&self.book) {
            Ok(())
        } else {
            Err(AccessError::Format("book"))
        }
    }
}

/// Whether `text` is 16 bytes in lowercase hex (a book or publication id).
fn is_hex_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Seals `request` (checked first) to the library's seal key `library_key` of
/// `generation`, as the mailbox record `binding` of kind `book_request`; `ephemeral`
/// is a fresh random seed.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::access::{open_book_request, seal_book_request, Binding, BookRequest};
/// use shelfgauge_core::crypto::SealKey;
///
/// let library = SealKey::from_seed([1; 32]);
/// let binding = Binding { library: &[3; 16], requester: &[4; 16], request_id: "b1", between_hubs: false };
/// let request = BookRequest { book: "ab".repeat(16), at: 5 };
/// let sealed = seal_book_request(&library.public(), 1, &binding, &request, [6; 32]).unwrap();
/// assert_eq!(open_book_request(&library, &binding, &sealed).unwrap(), request);
/// ```
pub fn seal_book_request(
    library_key: &[u8; PUBLIC_KEY_LEN],
    generation: u32,
    binding: &Binding<'_>,
    request: &BookRequest,
    ephemeral: [u8; SEED_LEN],
) -> Result<Vec<u8>, AccessError> {
    request.check()?;
    let plain = json_record(BOOK_REQUEST_VERSION, request);
    Ok(mailbox::seal(
        library_key,
        generation,
        &binding.envelope_of(BOOK_REQUEST),
        &plain,
        ephemeral,
    )?)
}

/// Opens the book request `sealed` of `binding` (the sender as the hub stamped it)
/// with the library's seal key of the generation it names, and checks its bounds.
pub fn open_book_request(
    key: &SealKey,
    binding: &Binding<'_>,
    sealed: &[u8],
) -> Result<BookRequest, AccessError> {
    let plain = mailbox::open(key, &binding.envelope_of(BOOK_REQUEST), sealed)?;
    read_plain_book_request(&plain)
}

/// Reads a book request from its opened (padded) plaintext, as the library keeps it
/// after [`mailbox::open`].
pub fn read_plain_book_request(plain: &[u8]) -> Result<BookRequest, AccessError> {
    let request: BookRequest = read_record(BOOK_REQUEST_VERSION, plain, "book request")?;
    request.check()?;
    Ok(request)
}

/// The answer to a book request: taken up, or refused with a reason (a message
/// [`RECEIPT`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// The book request's record id.
    pub request: String,
    /// The audience catalog's book id, hex.
    pub book: String,
    /// [`SEEN`] or [`REFUSED`].
    pub state: String,
    /// Why it was refused: one of [`SHARE_REFUSALS`] (only with [`REFUSED`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Receipt {
    /// Checks the policy: a valid request id and book id, `seen` without a reason or
    /// `refused` with one of [`SHARE_REFUSALS`].
    pub fn check(&self) -> Result<(), AccessError> {
        if !mailbox::valid_record_id(&self.request) || !is_hex_id(&self.book) {
            return Err(AccessError::Format("receipt"));
        }
        match (self.state.as_str(), self.reason.as_deref()) {
            (SEEN, None) => Ok(()),
            (REFUSED, Some(reason)) if SHARE_REFUSALS.contains(&reason) => Ok(()),
            _ => Err(AccessError::Format("receipt")),
        }
    }
}

/// A shared copy of a book (a message [`LENT_BOOK`]): where it lies on the lending
/// library's hub, its book key, and what the person's shelf shows of it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LentBook {
    /// The book request's record id.
    pub request: String,
    /// The audience catalog's book id, hex.
    pub book: String,
    /// The shared copy's publication id, hex.
    pub publication: String,
    /// The publication's book key (base64url of 32 bytes): the person's device keeps
    /// it, so the copy opens whatever audience key generation sealed its header.
    pub book_key: String,
    /// The book's content key (base64url): one position and one set of marks per book.
    pub content_key: String,
    /// The publication format version.
    pub format_version: u16,
    /// The title (at most [`MAX_BOOK_TEXT_CHARS`]).
    pub title: String,
    /// The authors, joined (at most [`MAX_BOOK_TEXT_CHARS`]).
    pub authors: String,
    /// When the copy leaves the hub (Unix seconds).
    pub expires_at: i64,
}

impl std::fmt::Debug for LentBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LentBook")
            .field("request", &self.request)
            .field("publication", &self.publication)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl LentBook {
    /// Checks the policy: valid ids, a 32-byte book key, a content key of 1 to
    /// [`MAX_CONTENT_KEY_LEN`] bytes, title and authors within
    /// [`MAX_BOOK_TEXT_CHARS`].
    pub fn check(&self) -> Result<(), AccessError> {
        if !mailbox::valid_record_id(&self.request)
            || !is_hex_id(&self.book)
            || !is_hex_id(&self.publication)
        {
            return Err(AccessError::Format("lent_book"));
        }
        decode_exact::<32>(&self.book_key, "book_key")?;
        let content = URL_SAFE_NO_PAD
            .decode(&self.content_key)
            .map_err(|_| AccessError::Format("content_key"))?;
        if content.is_empty() || content.len() > MAX_CONTENT_KEY_LEN {
            return Err(AccessError::Format("content_key"));
        }
        if self.title.chars().count() > MAX_BOOK_TEXT_CHARS
            || self.authors.chars().count() > MAX_BOOK_TEXT_CHARS
        {
            return Err(AccessError::Format("lent_book"));
        }
        Ok(())
    }
}

/// `text` cut to at most [`MAX_BOOK_TEXT_CHARS`] characters (a title or authors).
pub fn book_text(text: &str) -> String {
    text.chars().take(MAX_BOOK_TEXT_CHARS).collect()
}

/// A message a lending library sends under a grant key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// One of [`MESSAGE_KINDS`] (a reader keeps one of a kind it does not know).
    pub kind: String,
    /// The grant's message counter: higher than every message before.
    pub n: u64,
    /// When it was sent (Unix seconds).
    pub at: i64,
    /// The kind's own fields.
    #[serde(flatten)]
    pub fields: BTreeMap<String, Value>,
}

impl Message {
    /// A message `audience_key` (V3 Phase 51) with the generation `key`, numbered `n`.
    pub fn audience_key(n: u64, at: i64, key: &AudienceKey) -> Self {
        let mut fields = BTreeMap::new();
        fields.insert("key_id".to_owned(), Value::from(key.key_id));
        fields.insert("key".to_owned(), Value::from(key.key.clone()));
        Message {
            kind: AUDIENCE_KEY.to_owned(),
            n,
            at,
            fields,
        }
    }

    /// A message `receipt` (V3 Phase 52), numbered `n`; `None` if it breaks the
    /// policy ([`Receipt::check`]).
    pub fn receipt(n: u64, at: i64, receipt: &Receipt) -> Option<Self> {
        receipt.check().ok()?;
        Some(Self::with_fields(RECEIPT, n, at, receipt))
    }

    /// A message `lent_book` (V3 Phase 52), numbered `n`; `None` if it breaks the
    /// policy ([`LentBook::check`]).
    pub fn lent_book(n: u64, at: i64, book: &LentBook) -> Option<Self> {
        book.check().ok()?;
        Some(Self::with_fields(LENT_BOOK, n, at, book))
    }

    fn with_fields<T: Serialize>(kind: &str, n: u64, at: i64, value: &T) -> Self {
        let fields = match serde_json::to_value(value).expect("serializable") {
            Value::Object(map) => map.into_iter().collect(),
            _ => BTreeMap::new(),
        };
        Message {
            kind: kind.to_owned(),
            n,
            at,
            fields,
        }
    }

    fn fields_as<T: for<'de> Deserialize<'de>>(&self, kind: &str) -> Option<T> {
        if self.kind != kind {
            return None;
        }
        let map: serde_json::Map<String, Value> = self.fields.clone().into_iter().collect();
        serde_json::from_value(Value::Object(map)).ok()
    }

    /// The receipt a `receipt` message carries, checked; `None` for another kind or
    /// one that breaks the policy.
    pub fn as_receipt(&self) -> Option<Receipt> {
        let receipt: Receipt = self.fields_as(RECEIPT)?;
        receipt.check().ok().map(|()| receipt)
    }

    /// The shared copy a `lent_book` message carries, checked; `None` for another kind
    /// or one that breaks the policy.
    pub fn as_lent_book(&self) -> Option<LentBook> {
        let book: LentBook = self.fields_as(LENT_BOOK)?;
        book.check().ok().map(|()| book)
    }

    /// The generation an `audience_key` message carries, checked; `None` for another
    /// kind or a bad key.
    pub fn audience(&self) -> Option<AudienceKey> {
        if self.kind != AUDIENCE_KEY {
            return None;
        }
        let key = AudienceKey {
            key_id: u32::try_from(self.fields.get("key_id")?.as_u64()?).ok()?,
            key: self.fields.get("key")?.as_str()?.to_owned(),
        };
        key.check().ok().map(|()| key)
    }
}

/// The associated data of a message under the grant key between `ends`.
fn message_associated_data(ends: &Ends<'_>) -> Vec<u8> {
    let mut ad = b"sg-grant".to_vec();
    ad.push(MESSAGE_VERSION);
    ad.push(u8::from(ends.between_hubs));
    ad.extend_from_slice(ends.library);
    ad.extend_from_slice(ends.requester);
    ad
}

/// Seals `message` under `grant_key` between `ends`; `nonce` must
/// never be used twice with one grant key (a random one per message).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::access::{open_message, seal_message, Ends, Message, REMOVED};
///
/// let message = Message { kind: REMOVED.into(), n: 1, at: 5, fields: Default::default() };
/// let ends = Ends { library: &[3; 16], requester: &[4; 16], between_hubs: false };
/// let sealed = seal_message(&[1; 32], &ends, &message, [7; 12]);
/// assert_eq!(open_message(&[1; 32], &ends, &sealed).unwrap(), message);
/// let other = Ends { requester: &[5; 16], ..ends };
/// assert!(open_message(&[1; 32], &other, &sealed).is_err());
/// let between = Ends { between_hubs: true, ..ends };
/// assert!(open_message(&[1; 32], &between, &sealed).is_err());
/// ```
pub fn seal_message(
    grant_key: &[u8; GRANT_KEY_LEN],
    ends: &Ends<'_>,
    message: &Message,
    nonce: [u8; NONCE_LEN],
) -> Vec<u8> {
    let plain = pad(&serde_json::to_vec(message).expect("serializable"));
    let ciphertext = Aes256Gcm::new(&Key::<Aes256Gcm>::from(*grant_key))
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &plain,
                aad: &message_associated_data(ends),
            },
        )
        .expect("AES-GCM encrypts any message below 64 GiB");
    let mut out = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
    out.push(MESSAGE_VERSION);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    out
}

/// Opens the message `sealed` under `grant_key` between `ends`.
pub fn open_message(
    grant_key: &[u8; GRANT_KEY_LEN],
    ends: &Ends<'_>,
    sealed: &[u8],
) -> Result<Message, AccessError> {
    if sealed.len() < 1 + NONCE_LEN + TAG_LEN || sealed[0] != MESSAGE_VERSION {
        return Err(AccessError::Format("message"));
    }
    let nonce: [u8; NONCE_LEN] = sealed[1..1 + NONCE_LEN].try_into().expect("nonce length");
    let plain = Aes256Gcm::new(&Key::<Aes256Gcm>::from(*grant_key))
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &sealed[1 + NONCE_LEN..],
                aad: &message_associated_data(ends),
            },
        )
        .map_err(|_| AccessError::Open)?;
    let json = unpad(&plain).map_err(|_| AccessError::Format("message"))?;
    serde_json::from_slice(json).map_err(|_| AccessError::Format("message"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIBRARY: [u8; 16] = [1; 16];
    const PERSON: [u8; 16] = [2; 16];
    const ENDS: Ends<'_> = Ends {
        library: &LIBRARY,
        requester: &PERSON,
        between_hubs: false,
    };

    fn binding(id: &str) -> Binding<'_> {
        Binding {
            library: &LIBRARY,
            requester: &PERSON,
            request_id: id,
            between_hubs: false,
        }
    }

    fn request(name: &str, message: Option<&str>) -> Request {
        Request::new(
            &SealKey::from_seed([5; 32]).public(),
            &token_text(&[6; 32]),
            name,
            message,
        )
    }

    #[test]
    fn a_request_opens_only_with_its_binding_and_is_padded() {
        let library = SealKey::from_seed([9; 32]);
        let req = request("Olga", Some("from the book club"));
        let sealed = seal_request(&library.public(), 4, &binding("a"), &req, [3; 32]).unwrap();
        assert_eq!(crypto::sealed_key_id(&sealed), Ok(4));
        assert_eq!(open_request(&library, &binding("a"), &sealed).unwrap(), req);
        assert!(open_request(&library, &binding("b"), &sealed).is_err());
        // A short and a longer message give the same size.
        let short = seal_request(
            &library.public(),
            4,
            &binding("a"),
            &request("O", None),
            [3; 32],
        )
        .unwrap();
        assert_eq!(short.len(), sealed.len());
    }

    /// The largest record each kind makes (characters of four bytes in every text) fits
    /// [`MAX_RECORD_LEN`]: a hub that takes less would refuse requests and answers.
    #[test]
    fn the_largest_requests_and_answers_fit_the_smallest_record_size() {
        let wide = |n: usize| "\u{1F4DA}".repeat(n);
        let library = SealKey::from_seed([9; 32]);
        let id = "x".repeat(mailbox::MAX_RECORD_ID);
        let ask = request(&wide(MAX_NAME_CHARS), Some(&wide(MAX_MESSAGE_CHARS)));
        let key = |n: usize| AudienceKey::new(u32::MAX - n as u32, &[7; 32]);
        let answer = Answer {
            answer: GRANTED.into(),
            at: i64::MAX,
            grant: Some(Grant::new(
                &[8; 32],
                &token_text(&[9; 32]),
                (0..MAX_AUDIENCE_KEYS).map(key).collect(),
            )),
        };
        let book = BookRequest {
            book: "ab".repeat(16),
            at: i64::MAX,
        };
        let receipt = Receipt {
            request: id.clone(),
            book: "ab".repeat(16),
            state: REFUSED.into(),
            reason: Some("not-allowed".into()),
        };
        let lent = LentBook {
            request: id.clone(),
            book: "ab".repeat(16),
            publication: "cd".repeat(16),
            book_key: URL_SAFE_NO_PAD.encode([1; 32]),
            content_key: URL_SAFE_NO_PAD.encode([1; MAX_CONTENT_KEY_LEN]),
            format_version: u16::MAX,
            title: wide(MAX_BOOK_TEXT_CHARS),
            authors: wide(MAX_BOOK_TEXT_CHARS),
            expires_at: i64::MAX,
        };
        let message = |m: Message| seal_message(&[1; 32], &ENDS, &m, [7; 12]).len();
        let public = library.public();
        let sizes = [
            seal_request(&public, 1, &binding(&id), &ask, [3; 32])
                .unwrap()
                .len(),
            seal_book_request(&public, 1, &binding(&id), &book, [3; 32])
                .unwrap()
                .len(),
            seal_answer(&public, &binding(&id), &answer, [3; 32])
                .unwrap()
                .len(),
            message(Message::audience_key(u64::MAX, i64::MAX, &key(0))),
            message(Message::receipt(u64::MAX, i64::MAX, &receipt).unwrap()),
            message(Message::lent_book(u64::MAX, i64::MAX, &lent).unwrap()),
        ];
        let largest = *sizes.iter().max().unwrap();
        assert!(
            largest <= MAX_RECORD_LEN && largest > MAX_RECORD_LEN / 2,
            "{sizes:?}"
        );
    }

    #[test]
    fn requests_out_of_bounds_are_refused() {
        let library = SealKey::from_seed([9; 32]);
        for bad in [
            request("", None),
            request(&"n".repeat(MAX_NAME_CHARS + 1), None),
            request("Olga", Some(&"m".repeat(MAX_MESSAGE_CHARS + 1))),
            Request {
                reply: "short".into(),
                ..request("Olga", None)
            },
            Request {
                one_time: "AAAA".into(),
                ..request("Olga", None)
            },
        ] {
            assert!(matches!(
                seal_request(&library.public(), 1, &binding("a"), &bad, [3; 32]),
                Err(AccessError::Format(_))
            ));
        }
        // An empty message is no message.
        assert_eq!(request("Olga", Some("  ")).message, None);
        assert!(
            request("я".repeat(MAX_NAME_CHARS).as_str(), None)
                .check()
                .is_ok()
        );
    }

    #[test]
    fn an_answer_opens_with_the_one_time_key_and_its_request_only() {
        let one_time = SealKey::from_seed([5; 32]);
        let granted = Answer {
            answer: GRANTED.into(),
            at: 10,
            grant: Some(Grant::new(
                &[8; 32],
                &token_text(&[9; 32]),
                vec![AudienceKey::new(1, &[7; 32])],
            )),
        };
        let sealed = seal_answer(&one_time.public(), &binding("a"), &granted, [4; 32]).unwrap();
        assert_eq!(form(&sealed), Some(Form::Answer));
        let opened = open_answer(&one_time, &binding("a"), &sealed).unwrap();
        assert_eq!(opened.grant.unwrap().key().unwrap(), [8; 32]);
        assert!(open_answer(&one_time, &binding("b"), &sealed).is_err());
        assert!(open_answer(&SealKey::from_seed([6; 32]), &binding("a"), &sealed).is_err());
        // One within a hub is none between hubs, and the other way round.
        let between = Binding {
            between_hubs: true,
            ..binding("a")
        };
        assert!(open_answer(&one_time, &between, &sealed).is_err());
        let sealed = seal_answer(&one_time.public(), &between, &granted, [4; 32]).unwrap();
        assert_eq!(open_answer(&one_time, &between, &sealed).unwrap(), granted);
        assert!(open_answer(&one_time, &binding("a"), &sealed).is_err());
    }

    #[test]
    fn answers_against_the_policy_are_refused() {
        let one_time = SealKey::from_seed([5; 32]).public();
        let mut patterned = Grant::new(
            &[8; 32],
            &token_text(&[9; 32]),
            vec![AudienceKey::new(1, &[7; 32])],
        );
        patterned.pattern = Some("*.mylib".into());
        for bad in [
            Answer {
                answer: GRANTED.into(),
                at: 1,
                grant: None,
            },
            Answer {
                answer: DECLINED.into(),
                at: 1,
                grant: Some(Grant::new(
                    &[8; 32],
                    &token_text(&[9; 32]),
                    vec![AudienceKey::new(1, &[7; 32])],
                )),
            },
            Answer {
                answer: "maybe".into(),
                at: 1,
                grant: None,
            },
            Answer {
                answer: GRANTED.into(),
                at: 1,
                grant: Some(patterned),
            },
            Answer {
                answer: GRANTED.into(),
                at: 1,
                grant: Some(Grant::new(
                    &[8; 32],
                    &token_text(&[9; 32]),
                    vec![AudienceKey::new(0, &[7; 32])],
                )),
            },
            Answer {
                answer: GRANTED.into(),
                at: 1,
                grant: Some(Grant::new(
                    &[8; 32],
                    &token_text(&[9; 32]),
                    (1..=5).map(|n| AudienceKey::new(n, &[7; 32])).collect(),
                )),
            },
        ] {
            assert!(seal_answer(&one_time, &binding("a"), &bad, [4; 32]).is_err());
        }
    }

    #[test]
    fn an_audience_key_message_carries_a_checked_generation() {
        let key = AudienceKey::new(3, &[9; 32]);
        let message = Message::audience_key(4, 8, &key);
        let sealed = seal_message(&[1; 32], &ENDS, &message, [2; 12]);
        let opened = open_message(&[1; 32], &ENDS, &sealed).unwrap();
        assert_eq!(opened.audience(), Some(key));
        assert_eq!(opened.audience().unwrap().bytes().unwrap(), [9; 32]);
        let mut bad = message.clone();
        bad.fields.insert("key".into(), Value::from("short"));
        assert_eq!(bad.audience(), None);
        let mut other = message;
        other.kind = REMOVED.into();
        assert_eq!(other.audience(), None);
        assert_eq!(
            format!("{:?}", AudienceKey::new(2, &[1; 32])),
            "AudienceKey(2, ..)"
        );
    }

    #[test]
    fn messages_are_bound_to_both_ids_and_keep_unknown_fields() {
        let mut fields = BTreeMap::new();
        fields.insert("later".into(), Value::from(3));
        let message = Message {
            kind: "audience_key".into(),
            n: 2,
            at: 7,
            fields,
        };
        let sealed = seal_message(&[1; 32], &ENDS, &message, [2; 12]);
        assert_eq!(form(&sealed), Some(Form::Message));
        assert_eq!(open_message(&[1; 32], &ENDS, &sealed).unwrap(), message);
        assert_eq!(
            open_message(
                &[1; 32],
                &Ends {
                    library: &PERSON,
                    requester: &LIBRARY,
                    between_hubs: false
                },
                &sealed
            ),
            Err(AccessError::Open)
        );
        assert_eq!(
            open_message(&[2; 32], &ENDS, &sealed),
            Err(AccessError::Open)
        );
        assert!(open_message(&[1; 32], &ENDS, &sealed[..20]).is_err());
    }

    fn lent(title: &str) -> LentBook {
        LentBook {
            request: "b-1".into(),
            book: "ab".repeat(16),
            publication: "cd".repeat(16),
            book_key: URL_SAFE_NO_PAD.encode([7; 32]),
            content_key: URL_SAFE_NO_PAD.encode([8; 16]),
            format_version: 2,
            title: title.into(),
            authors: "A. Author".into(),
            expires_at: 99,
        }
    }

    #[test]
    fn a_book_request_opens_only_as_a_book_request_of_its_binding() {
        let library = SealKey::from_seed([9; 32]);
        let req = BookRequest {
            book: "0f".repeat(16),
            at: 3,
        };
        let sealed = seal_book_request(&library.public(), 2, &binding("a"), &req, [3; 32]).unwrap();
        assert_eq!(
            open_book_request(&library, &binding("a"), &sealed).unwrap(),
            req
        );
        assert!(open_book_request(&library, &binding("b"), &sealed).is_err());
        // Never taken for an access request (another label), nor the other way round.
        assert!(open_request(&library, &binding("a"), &sealed).is_err());
        let access = seal_request(
            &library.public(),
            2,
            &binding("a"),
            &request("O", None),
            [3; 32],
        )
        .unwrap();
        assert!(open_book_request(&library, &binding("a"), &access).is_err());
        // A bad book id is refused before sealing.
        let bad = BookRequest {
            book: "AB".repeat(16),
            at: 3,
        };
        assert!(seal_book_request(&library.public(), 2, &binding("a"), &bad, [3; 32]).is_err());
    }

    #[test]
    fn receipts_and_shared_books_keep_to_their_policy() {
        let seen = Receipt {
            request: "b-1".into(),
            book: "ab".repeat(16),
            state: SEEN.into(),
            reason: None,
        };
        let message = Message::receipt(4, 5, &seen).unwrap();
        assert_eq!(message.as_receipt(), Some(seen.clone()));
        assert_eq!(message.as_lent_book(), None);
        let refused = Receipt {
            state: REFUSED.into(),
            reason: Some("limit".into()),
            ..seen.clone()
        };
        assert!(Message::receipt(4, 5, &refused).is_some());
        for bad in [
            Receipt {
                reason: Some("limit".into()),
                ..seen.clone()
            },
            Receipt {
                state: REFUSED.into(),
                reason: Some("because".into()),
                ..seen.clone()
            },
            Receipt {
                request: "a/b".into(),
                ..seen.clone()
            },
        ] {
            assert!(Message::receipt(4, 5, &bad).is_none(), "{bad:?}");
        }

        let book = lent("A title");
        let message = Message::lent_book(6, 7, &book).unwrap();
        assert_eq!(message.as_lent_book(), Some(book.clone()));
        let sealed = seal_message(&[1; 32], &ENDS, &message, [2; 12]);
        let opened = open_message(&[1; 32], &ENDS, &sealed).unwrap();
        assert_eq!(opened.as_lent_book(), Some(book.clone()));
        // The longest one fits the hub's default record size.
        let long = lent(&book_text(&"Ж".repeat(1000)));
        assert_eq!(long.title.chars().count(), MAX_BOOK_TEXT_CHARS);
        let longest = LentBook {
            authors: long.title.clone(),
            ..long
        };
        let message = Message::lent_book(u64::MAX, i64::MAX, &longest).unwrap();
        assert!(seal_message(&[1; 32], &ENDS, &message, [2; 12]).len() <= 4096);
        for bad in [
            LentBook {
                book_key: URL_SAFE_NO_PAD.encode([7; 16]),
                ..book.clone()
            },
            LentBook {
                content_key: String::new(),
                ..book.clone()
            },
            LentBook {
                publication: "x".into(),
                ..book.clone()
            },
            LentBook {
                title: "t".repeat(MAX_BOOK_TEXT_CHARS + 1),
                ..book.clone()
            },
        ] {
            assert!(Message::lent_book(1, 1, &bad).is_none());
        }
        // The book key never shows in a debug print.
        assert!(!format!("{book:?}").contains(&book.book_key));
    }
}
