//! Public-key constructions shared by the library and the hub's reader app: sealing
//! to a public key, sealing between two static keys (letters), and signatures.
//!
//! - **Sealing** is HPKE (RFC 9180), suite DHKEM(X25519, HKDF-SHA256), HKDF-SHA256,
//!   AES-256-GCM ([`SUITE_X25519_AES256`]), single-shot: one message per
//!   encapsulation. Base mode to a [`SealKey`] ([`seal`], [`open`]); Auth mode between
//!   two [`MailKey`]s ([`seal_letter`], [`open_letter`]), which proves the sender to the
//!   recipient alone and is repudiable (whoever holds the recipient's private key could
//!   have made it).
//! - **Signatures** are Ed25519 (RFC 8032), verified strictly (no small-order keys, no
//!   malleable signatures): a library's [`SigningKey`] ([`sign`], [`verify`]) and a
//!   member's [`SenderKey`] in a group conversation ([`sign_message`],
//!   [`verify_message`]).
//! - **One key pair, one use** (S33): the four key types cannot be mixed, and every use
//!   has its own label ([`SealLabel`], [`MailLabel`], [`SignLabel`], and
//!   `conversation_message` for a sender key).
//!
//! HPKE's `info` is `"shelfgauge "` ‖ label ‖ `" v1"` ‖ 0 ‖ context, where the context
//! is the caller's binding (the account or library ids of both sides and the record's
//! client id), at most [`MAX_CONTEXT`] bytes; the AEAD's associated data stays empty
//! (RFC 9180 section 8.1). A signature covers `"shelfgauge "` ‖ label ‖ `" v1"` ‖ 0 ‖
//! message.
//!
//! A sealed message is `[version u8 = 1][suite u8 = 1][key_id u32 BE][enc 32]`
//! `[ciphertext + tag]`; `key_id` names the recipient key's generation.
//!
//! As everywhere in this crate, the caller supplies the randomness: a key pair is made
//! from a 32-byte seed, and every seal takes a fresh 32-byte ephemeral seed (`ikmE`). A
//! seed must come from a cryptographic random source and never be used twice. The seed
//! is what is stored of a private key. A key pair of a kind is made from
//! `k = HMAC-SHA256(seed, "shelfgauge " ‖ kind ‖ " key v1")` ([`KeyKind`]): X25519 by
//! RFC 9180's `DeriveKeyPair(k)`, Ed25519 with `k` as its RFC 8032 secret key; so one
//! seed never gives the same key pair to two uses (S33), even where the seeds travel
//! untyped (the reader app). HPKE itself has no replay protection: the
//! mailbox's unique client id, bound in the context, gives it.

use std::convert::Infallible;
use std::fmt;

use ed25519_dalek::Signer;
use hmac::{Hmac, Mac};
use hpke::aead::AesGcm256;
use hpke::kdf::HkdfSha256;
use hpke::kem::X25519HkdfSha256;
use hpke::rand_core::{TryCryptoRng, TryRng};
use hpke::{Deserializable, Kem as _, OpModeR, OpModeS, Serializable};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

type Kem = X25519HkdfSha256;
type KemPrivate = <Kem as hpke::Kem>::PrivateKey;
type KemPublic = <Kem as hpke::Kem>::PublicKey;
type Encapped = <Kem as hpke::Kem>::EncappedKey;

/// The length of a seed: a private key as stored, or a seal's ephemeral randomness.
pub const SEED_LEN: usize = 32;

/// The length of a public key (X25519 or Ed25519).
pub const PUBLIC_KEY_LEN: usize = 32;

/// The length of an Ed25519 signature.
pub const SIGNATURE_LEN: usize = 64;

/// The length of a key's [`fingerprint`].
pub const FINGERPRINT_LEN: usize = 16;

/// The version of the sealed format.
pub const SEALED_VERSION: u8 = 1;

/// The suite DHKEM(X25519, HKDF-SHA256), HKDF-SHA256, AES-256-GCM.
pub const SUITE_X25519_AES256: u8 = 1;

/// The most bytes of a caller's context bound into a seal.
pub const MAX_CONTEXT: usize = 1024;

/// The length of a sealed message's header: version, suite, `key_id`, encapsulated key.
pub const SEALED_HEADER_LEN: usize = 6 + PUBLIC_KEY_LEN;

/// The length of AES-256-GCM's tag.
const TAG_LEN: usize = 16;

/// Why a seal, an opening or a signature check failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    /// Shorter than its header and tag.
    #[error("the sealed message is truncated")]
    Truncated,
    /// A version of the sealed format this build does not know.
    #[error("unsupported sealed version {0}")]
    UnsupportedVersion(u8),
    /// A suite this build does not know.
    #[error("unsupported suite {0}")]
    UnsupportedSuite(u8),
    /// The caller's context is longer than [`MAX_CONTEXT`].
    #[error("the context is too long")]
    ContextTooLong,
    /// A public key that cannot be used (not a point, or of small order).
    #[error("the public key is not usable")]
    PublicKey,
    /// Another key, label or context, another sender, or altered data.
    #[error("the message does not open with this key in this place")]
    Open,
    /// The signature does not verify.
    #[error("the signature does not verify")]
    Signature,
}

impl CryptoError {
    /// A stable short name of the error (`truncated`, `unsupported_version`,
    /// `unsupported_suite`, `context_too_long`, `public_key`, `open`, `signature`), as
    /// the interop vectors and the reader app name it.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Truncated => "truncated",
            Self::UnsupportedVersion(_) => "unsupported_version",
            Self::UnsupportedSuite(_) => "unsupported_suite",
            Self::ContextTooLong => "context_too_long",
            Self::PublicKey => "public_key",
            Self::Open => "open",
            Self::Signature => "signature",
        }
    }
}

/// The uses of sealing to a [`SealKey`] (HPKE Base mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealLabel {
    /// A request for access to a library's catalog, to the library's seal key.
    AccessRequest,
    /// A request for a book from someone outside the library, to its seal key.
    BookRequest,
    /// A request for a cover from someone outside the library, to its seal key.
    CoverRequest,
    /// A library's grant, to the request's one-time key.
    Grant,
}

impl SealLabel {
    /// All of them, in the order of their declaration.
    pub const ALL: [Self; 4] = [
        Self::AccessRequest,
        Self::BookRequest,
        Self::CoverRequest,
        Self::Grant,
    ];

    /// The one named `name` (as [`Self::as_str`] gives it), or `None`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::crypto::SealLabel;
    ///
    /// assert_eq!(SealLabel::from_name("access_request"), Some(SealLabel::AccessRequest));
    /// assert_eq!(SealLabel::from_name("nothing"), None);
    /// ```
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "access_request" => Some(Self::AccessRequest),
            "book_request" => Some(Self::BookRequest),
            "cover_request" => Some(Self::CoverRequest),
            "grant" => Some(Self::Grant),
            _ => None,
        }
    }

    /// The label's name in `info`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AccessRequest => "access_request",
            Self::BookRequest => "book_request",
            Self::CoverRequest => "cover_request",
            Self::Grant => "grant",
        }
    }
}

/// The uses of sealing between two [`MailKey`]s (HPKE Auth mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailLabel {
    /// A letter between two accounts, or from or to a library.
    Letter,
    /// A group conversation's key, to one member.
    ConversationKey,
}

impl MailLabel {
    /// All of them, in the order of their declaration.
    pub const ALL: [Self; 2] = [Self::Letter, Self::ConversationKey];

    /// The one named `name` (as [`Self::as_str`] gives it), or `None`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::crypto::MailLabel;
    ///
    /// assert_eq!(MailLabel::from_name("letter"), Some(MailLabel::Letter));
    /// assert_eq!(MailLabel::from_name("nothing"), None);
    /// ```
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "letter" => Some(Self::Letter),
            "conversation_key" => Some(Self::ConversationKey),
            _ => None,
        }
    }

    /// The label's name in `info`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Letter => "letter",
            Self::ConversationKey => "conversation_key",
        }
    }
}

/// The uses of an Ed25519 signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignLabel {
    /// A library's card.
    Card,
    /// A change of a library's keys, signed by the old signing key.
    KeyChange,
    /// A hub's stamp on a forwarded message.
    HubStamp,
}

impl SignLabel {
    /// All of them, in the order of their declaration.
    pub const ALL: [Self; 3] = [Self::Card, Self::KeyChange, Self::HubStamp];

    /// The one named `name` (as [`Self::as_str`] gives it), or `None`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::crypto::SignLabel;
    ///
    /// assert_eq!(SignLabel::from_name("card"), Some(SignLabel::Card));
    /// assert_eq!(SignLabel::from_name("nothing"), None);
    /// ```
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "card" => Some(Self::Card),
            "key_change" => Some(Self::KeyChange),
            "hub_stamp" => Some(Self::HubStamp),
            _ => None,
        }
    }

    /// The label's name in the signed message.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Card => "card",
            Self::KeyChange => "key_change",
            Self::HubStamp => "hub_stamp",
        }
    }
}

/// The kinds of keys, as named in a [`fingerprint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// A [`SealKey`]'s public part.
    Seal,
    /// A [`MailKey`]'s public part.
    Mail,
    /// A [`SigningKey`]'s public part.
    Signing,
    /// A [`SenderKey`]'s public part.
    Sender,
}

impl KeyKind {
    /// All of them, in the order of their declaration.
    pub const ALL: [Self; 4] = [Self::Seal, Self::Mail, Self::Signing, Self::Sender];

    /// The one named `name` (as [`Self::as_str`] gives it), or `None`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::crypto::KeyKind;
    ///
    /// assert_eq!(KeyKind::from_name("seal"), Some(KeyKind::Seal));
    /// assert_eq!(KeyKind::from_name("nothing"), None);
    /// ```
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "seal" => Some(Self::Seal),
            "mail" => Some(Self::Mail),
            "signing" => Some(Self::Signing),
            "sender" => Some(Self::Sender),
            _ => None,
        }
    }

    /// The kind's name in a fingerprint.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Seal => "seal",
            Self::Mail => "mail",
            Self::Signing => "signing",
            Self::Sender => "sender",
        }
    }
}

/// `"shelfgauge "` ‖ label ‖ `" v1"` ‖ 0 ‖ data.
fn labelled(label: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + label.len() + data.len());
    out.extend_from_slice(b"shelfgauge ");
    out.extend_from_slice(label.as_bytes());
    out.extend_from_slice(b" v1\0");
    out.extend_from_slice(data);
    out
}

fn info(label: &str, context: &[u8]) -> Result<Vec<u8>, CryptoError> {
    if context.len() > MAX_CONTEXT {
        return Err(CryptoError::ContextTooLong);
    }
    Ok(labelled(label, context))
}

/// The fingerprint of a public key: `sha256("shelfgauge key" ‖ 0 ‖ kind ‖ 0 ‖ key)`,
/// its first 16 bytes; for pinning a key and for showing a change.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::{fingerprint, KeyKind, SealKey};
///
/// let public = SealKey::from_seed([7; 32]).public();
/// assert_ne!(fingerprint(KeyKind::Seal, &public), fingerprint(KeyKind::Mail, &public));
/// ```
pub fn fingerprint(kind: KeyKind, public: &[u8; PUBLIC_KEY_LEN]) -> [u8; FINGERPRINT_LEN] {
    let mut hash = Sha256::new();
    hash.update(b"shelfgauge key\0");
    hash.update(kind.as_str().as_bytes());
    hash.update([0]);
    hash.update(public);
    let digest = hash.finalize();
    let mut out = [0; FINGERPRINT_LEN];
    out.copy_from_slice(&digest[..FINGERPRINT_LEN]);
    out
}

/// The private key material of a key pair of `kind` made from `seed`:
/// `HMAC-SHA256(seed, "shelfgauge " ‖ kind ‖ " key v1")`.
fn kind_key(kind: KeyKind, seed: &[u8; SEED_LEN]) -> [u8; SEED_LEN] {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(seed)
        .expect("HMAC takes a key of any length");
    mac.update(b"shelfgauge ");
    mac.update(kind.as_str().as_bytes());
    mac.update(b" key v1");
    mac.finalize().into_bytes().into()
}

/// An X25519 key pair, kept with the seed it was made from.
struct Pair {
    seed: [u8; SEED_LEN],
    private: KemPrivate,
    public: KemPublic,
}

impl Pair {
    /// The key pair of a kind (seal or mail) made from `seed`.
    fn of_kind(kind: KeyKind, seed: [u8; SEED_LEN]) -> Self {
        let mut ikm = kind_key(kind, &seed);
        let pair = Self::from_ikm(seed, &ikm);
        ikm.zeroize();
        pair
    }

    /// RFC 9180's `DeriveKeyPair(ikm)`, kept with `seed`.
    fn from_ikm(seed: [u8; SEED_LEN], ikm: &[u8]) -> Self {
        let (private, public) = Kem::derive_keypair(ikm);
        Self {
            seed,
            private,
            public,
        }
    }

    fn public(&self) -> [u8; PUBLIC_KEY_LEN] {
        self.public.to_bytes().into()
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

/// An X25519 key pair that others seal to (HPKE Base mode): a library's seal key, a
/// request's one-time key.
pub struct SealKey(Pair);

impl SealKey {
    /// The key pair of a 32-byte seed (see the module's docs).
    pub fn from_seed(seed: [u8; SEED_LEN]) -> Self {
        Self(Pair::of_kind(KeyKind::Seal, seed))
    }

    /// The seed, as the private key is stored.
    pub fn seed(&self) -> &[u8; SEED_LEN] {
        &self.0.seed
    }

    /// The public key.
    pub fn public(&self) -> [u8; PUBLIC_KEY_LEN] {
        self.0.public()
    }
}

impl fmt::Debug for SealKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SealKey(..)")
    }
}

/// An X25519 key pair for letters (HPKE Auth mode): a person's or a library's mail key.
pub struct MailKey(Pair);

impl MailKey {
    /// The key pair of a 32-byte seed (see the module's docs).
    pub fn from_seed(seed: [u8; SEED_LEN]) -> Self {
        Self(Pair::of_kind(KeyKind::Mail, seed))
    }

    /// The seed, as the private key is stored.
    pub fn seed(&self) -> &[u8; SEED_LEN] {
        &self.0.seed
    }

    /// The public key.
    pub fn public(&self) -> [u8; PUBLIC_KEY_LEN] {
        self.0.public()
    }
}

impl fmt::Debug for MailKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MailKey(..)")
    }
}

/// An Ed25519 key pair, kept with the seed it was made from.
struct Ed25519 {
    seed: [u8; SEED_LEN],
    key: ed25519_dalek::SigningKey,
}

impl Ed25519 {
    /// The key pair of a kind (signing or sender) made from `seed`.
    fn of_kind(kind: KeyKind, seed: [u8; SEED_LEN]) -> Self {
        let mut secret = kind_key(kind, &seed);
        let key = ed25519_dalek::SigningKey::from_bytes(&secret);
        secret.zeroize();
        Self { seed, key }
    }
}

impl Drop for Ed25519 {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

/// An Ed25519 key pair: a library's signing key.
pub struct SigningKey(Ed25519);

impl SigningKey {
    /// The key pair of a 32-byte seed (see the module's docs).
    pub fn from_seed(seed: [u8; SEED_LEN]) -> Self {
        Self(Ed25519::of_kind(KeyKind::Signing, seed))
    }

    /// The seed, as the private key is stored.
    pub fn seed(&self) -> &[u8; SEED_LEN] {
        &self.0.seed
    }

    /// The public key.
    pub fn public(&self) -> [u8; PUBLIC_KEY_LEN] {
        self.0.key.verifying_key().to_bytes()
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SigningKey(..)")
    }
}

/// The label of a group conversation's messages, signed with a [`SenderKey`].
const CONVERSATION_MESSAGE: &str = "conversation_message";

/// An Ed25519 key pair of one member in one group conversation: it signs that member's
/// messages there and nothing else (S33), made anew with every generation of the
/// conversation key.
pub struct SenderKey(Ed25519);

impl SenderKey {
    /// The key pair of a 32-byte seed (see the module's docs).
    pub fn from_seed(seed: [u8; SEED_LEN]) -> Self {
        Self(Ed25519::of_kind(KeyKind::Sender, seed))
    }

    /// The seed, as the private key is stored.
    pub fn seed(&self) -> &[u8; SEED_LEN] {
        &self.0.seed
    }

    /// The public key.
    pub fn public(&self) -> [u8; PUBLIC_KEY_LEN] {
        self.0.key.verifying_key().to_bytes()
    }
}

impl fmt::Debug for SenderKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SenderKey(..)")
    }
}

/// The RNG hpke draws the ephemeral key from: the caller's seed, then (should it ever
/// ask for more) SHA-256 of the seed and a counter.
struct SeedRng {
    seed: [u8; SEED_LEN],
    block: [u8; 32],
    used: usize,
    counter: u32,
}

impl SeedRng {
    fn new(seed: [u8; SEED_LEN]) -> Self {
        Self {
            seed,
            block: seed,
            used: 0,
            counter: 0,
        }
    }
}

impl Drop for SeedRng {
    fn drop(&mut self) {
        self.seed.zeroize();
        self.block.zeroize();
    }
}

impl TryRng for SeedRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        let mut bytes = [0; 4];
        self.try_fill_bytes(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut bytes = [0; 8];
        self.try_fill_bytes(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        for byte in dst {
            if self.used == self.block.len() {
                self.counter += 1;
                let mut hash = Sha256::new();
                hash.update(b"shelfgauge seed stream\0");
                hash.update(self.seed);
                hash.update(self.counter.to_be_bytes());
                self.block = hash.finalize().into();
                self.used = 0;
            }
            *byte = self.block[self.used];
            self.used += 1;
        }
        Ok(())
    }
}

impl TryCryptoRng for SeedRng {}

fn public_key(bytes: &[u8; PUBLIC_KEY_LEN]) -> Result<KemPublic, CryptoError> {
    KemPublic::from_bytes(bytes).map_err(|_| CryptoError::PublicKey)
}

/// HPKE single-shot seal in `mode` (the raw construction, also checked against RFC
/// 9180's vectors).
fn hpke_seal(
    mode: &OpModeS<Kem>,
    recipient: &KemPublic,
    info: &[u8],
    aad: &[u8],
    plaintext: &[u8],
    ephemeral: [u8; SEED_LEN],
) -> Result<([u8; PUBLIC_KEY_LEN], Vec<u8>), CryptoError> {
    let (enc, ciphertext) = hpke::single_shot_seal_with_rng::<AesGcm256, HkdfSha256, Kem>(
        mode,
        recipient,
        info,
        plaintext,
        aad,
        &mut SeedRng::new(ephemeral),
    )
    // Encapsulation fails only for a small-order recipient key (an all-zero shared
    // secret); sealing itself cannot fail below 64 GiB.
    .map_err(|_| CryptoError::PublicKey)?;
    Ok((enc.to_bytes().into(), ciphertext))
}

fn hpke_open(
    mode: &OpModeR<Kem>,
    private: &KemPrivate,
    enc: &[u8],
    info: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let enc = Encapped::from_bytes(enc).map_err(|_| CryptoError::Open)?;
    hpke::single_shot_open::<AesGcm256, HkdfSha256, Kem>(mode, private, &enc, info, ciphertext, aad)
        .map_err(|_| CryptoError::Open)
}

fn frame(key_id: u32, enc: [u8; PUBLIC_KEY_LEN], ciphertext: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(SEALED_HEADER_LEN + ciphertext.len());
    out.push(SEALED_VERSION);
    out.push(SUITE_X25519_AES256);
    out.extend_from_slice(&key_id.to_be_bytes());
    out.extend_from_slice(&enc);
    out.extend_from_slice(&ciphertext);
    out
}

/// The parts of a sealed message: `key_id`, encapsulated key, ciphertext.
fn unframe(sealed: &[u8]) -> Result<(u32, &[u8], &[u8]), CryptoError> {
    let (&version, rest) = sealed.split_first().ok_or(CryptoError::Truncated)?;
    if version != SEALED_VERSION {
        return Err(CryptoError::UnsupportedVersion(version));
    }
    let (&suite, _) = rest.split_first().ok_or(CryptoError::Truncated)?;
    if suite != SUITE_X25519_AES256 {
        return Err(CryptoError::UnsupportedSuite(suite));
    }
    if sealed.len() < SEALED_HEADER_LEN + TAG_LEN {
        return Err(CryptoError::Truncated);
    }
    let key_id = u32::from_be_bytes(sealed[2..6].try_into().expect("four bytes"));
    let (enc, ciphertext) = sealed[6..].split_at(PUBLIC_KEY_LEN);
    Ok((key_id, enc, ciphertext))
}

/// The recipient key's generation named by a sealed message (from [`seal`] or
/// [`seal_letter`]), to pick the private key that opens it.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::{seal, sealed_key_id, SealKey, SealLabel};
///
/// let library = SealKey::from_seed([1; 32]);
/// let sealed = seal(&library.public(), 3, SealLabel::AccessRequest, b"", b"hi", [2; 32]).unwrap();
/// assert_eq!(sealed_key_id(&sealed), Ok(3));
/// ```
pub fn sealed_key_id(sealed: &[u8]) -> Result<u32, CryptoError> {
    unframe(sealed).map(|(key_id, _, _)| key_id)
}

/// Seals `plaintext` to the public seal key `recipient` (generation `key_id`) for the
/// use `label`, bound to `context`; `ephemeral` is a fresh random seed of this call
/// alone.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::{open, seal, SealKey, SealLabel};
///
/// let library = SealKey::from_seed([1; 32]);
/// let sealed = seal(&library.public(), 1, SealLabel::AccessRequest, b"ctx", b"may I?", [2; 32])
///     .unwrap();
/// assert_eq!(open(&library, SealLabel::AccessRequest, b"ctx", &sealed).unwrap(), b"may I?");
/// assert!(open(&library, SealLabel::BookRequest, b"ctx", &sealed).is_err());
/// ```
pub fn seal(
    recipient: &[u8; PUBLIC_KEY_LEN],
    key_id: u32,
    label: SealLabel,
    context: &[u8],
    plaintext: &[u8],
    ephemeral: [u8; SEED_LEN],
) -> Result<Vec<u8>, CryptoError> {
    let info = info(label.as_str(), context)?;
    let (enc, ciphertext) = hpke_seal(
        &OpModeS::Base,
        &public_key(recipient)?,
        &info,
        b"",
        plaintext,
        ephemeral,
    )?;
    Ok(frame(key_id, enc, ciphertext))
}

/// Opens a message [`seal`]ed to `key` for the use `label` and `context`.
pub fn open(
    key: &SealKey,
    label: SealLabel,
    context: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let info = info(label.as_str(), context)?;
    let (_, enc, ciphertext) = unframe(sealed)?;
    hpke_open(&OpModeR::Base, &key.0.private, enc, &info, b"", ciphertext)
}

/// Seals a letter from `sender` to the public mail key `recipient` (generation
/// `key_id`) for the use `label`, bound to `context` (both sides' ids and the letter's
/// client id); `ephemeral` is a fresh random seed of this call alone. Only the
/// recipient opens it, and it proves the sender to the recipient alone.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::{open_letter, seal_letter, MailKey, MailLabel};
///
/// let (alice, bob) = (MailKey::from_seed([1; 32]), MailKey::from_seed([2; 32]));
/// let sealed =
///     seal_letter(&alice, &bob.public(), 1, MailLabel::Letter, b"ids", b"hello", [3; 32])
///         .unwrap();
/// let plain = open_letter(&bob, &alice.public(), MailLabel::Letter, b"ids", &sealed).unwrap();
/// assert_eq!(plain, b"hello");
/// // Not from someone else.
/// let eve = MailKey::from_seed([4; 32]);
/// assert!(open_letter(&bob, &eve.public(), MailLabel::Letter, b"ids", &sealed).is_err());
/// ```
pub fn seal_letter(
    sender: &MailKey,
    recipient: &[u8; PUBLIC_KEY_LEN],
    key_id: u32,
    label: MailLabel,
    context: &[u8],
    plaintext: &[u8],
    ephemeral: [u8; SEED_LEN],
) -> Result<Vec<u8>, CryptoError> {
    let info = info(label.as_str(), context)?;
    let mode = OpModeS::Auth((sender.0.private.clone(), sender.0.public.clone()));
    let (enc, ciphertext) = hpke_seal(
        &mode,
        &public_key(recipient)?,
        &info,
        b"",
        plaintext,
        ephemeral,
    )?;
    Ok(frame(key_id, enc, ciphertext))
}

/// Opens a letter [`seal_letter`]ed to `key` by the holder of the public mail key
/// `sender`, for the use `label` and `context`.
pub fn open_letter(
    key: &MailKey,
    sender: &[u8; PUBLIC_KEY_LEN],
    label: MailLabel,
    context: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let info = info(label.as_str(), context)?;
    let (_, enc, ciphertext) = unframe(sealed)?;
    let sender = public_key(sender)?;
    hpke_open(
        &OpModeR::Auth(sender),
        &key.0.private,
        enc,
        &info,
        b"",
        ciphertext,
    )
}

/// Signs `message` for the use `label`.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::{sign, verify, SignLabel, SigningKey};
///
/// let library = SigningKey::from_seed([5; 32]);
/// let signature = sign(&library, SignLabel::Card, b"card");
/// assert!(verify(&library.public(), SignLabel::Card, b"card", &signature).is_ok());
/// assert!(verify(&library.public(), SignLabel::KeyChange, b"card", &signature).is_err());
/// ```
pub fn sign(key: &SigningKey, label: SignLabel, message: &[u8]) -> [u8; SIGNATURE_LEN] {
    key.0
        .key
        .sign(&labelled(label.as_str(), message))
        .to_bytes()
}

/// Signs a group conversation's `message` with the member's sender key (the label
/// `conversation_message`).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::{sign_message, verify_message, SenderKey};
///
/// let member = SenderKey::from_seed([6; 32]);
/// let signature = sign_message(&member, b"hello all");
/// assert!(verify_message(&member.public(), b"hello all", &signature).is_ok());
/// ```
pub fn sign_message(key: &SenderKey, message: &[u8]) -> [u8; SIGNATURE_LEN] {
    key.0
        .key
        .sign(&labelled(CONVERSATION_MESSAGE, message))
        .to_bytes()
}

/// Checks a [`sign`]ature of `message` for the use `label` by the public signing key
/// `public`, strictly (RFC 8032 with no small-order keys and no malleable signatures).
pub fn verify(
    public: &[u8; PUBLIC_KEY_LEN],
    label: SignLabel,
    message: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> Result<(), CryptoError> {
    verify_labelled(public, label.as_str(), message, signature)
}

/// Checks a [`sign_message`] signature of a group conversation's `message` by the
/// member's public sender key `public`, strictly as [`verify`].
pub fn verify_message(
    public: &[u8; PUBLIC_KEY_LEN],
    message: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> Result<(), CryptoError> {
    verify_labelled(public, CONVERSATION_MESSAGE, message, signature)
}

fn verify_labelled(
    public: &[u8; PUBLIC_KEY_LEN],
    label: &str,
    message: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> Result<(), CryptoError> {
    let public =
        ed25519_dalek::VerifyingKey::from_bytes(public).map_err(|_| CryptoError::PublicKey)?;
    let signature = ed25519_dalek::Signature::from_bytes(signature);
    public
        .verify_strict(&labelled(label, message), &signature)
        .map_err(|_| CryptoError::Signature)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    fn field(vector: &serde_json::Value, name: &str) -> Vec<u8> {
        unhex(vector[name].as_str().unwrap())
    }

    fn array(bytes: Vec<u8>) -> [u8; 32] {
        bytes.try_into().unwrap()
    }

    // The standards' own vectors stay in the repository root with our vectors
    // (`tests/fixtures/crypto/`).
    #[test]
    fn hpke_matches_rfc_9180() {
        let file: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/crypto/rfc9180.json"))
                .unwrap();
        let vectors = file["vectors"].as_array().unwrap();
        assert_eq!(vectors.len(), 2);
        for vector in vectors {
            let mode = vector["mode"].as_u64().unwrap();
            let recipient = Pair::from_ikm([0; 32], &field(vector, "ikmR"));
            assert_eq!(recipient.public().to_vec(), field(vector, "pkRm"));
            assert_eq!(
                Pair::from_ikm([0; 32], &field(vector, "ikmE"))
                    .public()
                    .to_vec(),
                field(vector, "pkEm")
            );
            let (info, aad, pt) = (
                field(vector, "info"),
                field(vector, "aad"),
                field(vector, "pt"),
            );
            let (enc, ct) = match mode {
                0 => hpke_seal(
                    &OpModeS::Base,
                    &recipient.public,
                    &info,
                    &aad,
                    &pt,
                    array(field(vector, "ikmE")),
                )
                .unwrap(),
                2 => {
                    let sender = Pair::from_ikm([0; 32], &field(vector, "ikmS"));
                    assert_eq!(sender.public().to_vec(), field(vector, "pkSm"));
                    let mode = OpModeS::Auth((sender.private.clone(), sender.public.clone()));
                    hpke_seal(
                        &mode,
                        &recipient.public,
                        &info,
                        &aad,
                        &pt,
                        array(field(vector, "ikmE")),
                    )
                    .unwrap()
                }
                other => panic!("mode {other}"),
            };
            assert_eq!(enc.to_vec(), field(vector, "enc"), "mode {mode}");
            assert_eq!(ct, field(vector, "ct"), "mode {mode}");
            let opened = match mode {
                0 => hpke_open(&OpModeR::Base, &recipient.private, &enc, &info, &aad, &ct),
                _ => {
                    let sender = public_key(&array(field(vector, "pkSm"))).unwrap();
                    hpke_open(
                        &OpModeR::Auth(sender),
                        &recipient.private,
                        &enc,
                        &info,
                        &aad,
                        &ct,
                    )
                }
            };
            assert_eq!(opened.unwrap(), pt, "mode {mode}");
        }
    }

    #[test]
    fn ed25519_matches_rfc_8032() {
        let file: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/crypto/rfc8032.json"))
                .unwrap();
        let vectors = file["vectors"].as_array().unwrap();
        assert_eq!(vectors.len(), 5);
        for vector in vectors {
            // The RFC's secret key as it is, not made from a seed by kind.
            let key = ed25519_dalek::SigningKey::from_bytes(&array(field(vector, "secret_key")));
            let public = array(field(vector, "public_key"));
            assert_eq!(key.verifying_key().to_bytes(), public);
            let message = field(vector, "message");
            let signature: [u8; SIGNATURE_LEN] = field(vector, "signature").try_into().unwrap();
            // Unlabelled, as the RFC signs.
            assert_eq!(key.sign(&message).to_bytes(), signature);
            assert_eq!(verify_labelled_raw(&public, &message, &signature), Ok(()));
        }
    }

    fn verify_labelled_raw(
        public: &[u8; PUBLIC_KEY_LEN],
        message: &[u8],
        signature: &[u8; SIGNATURE_LEN],
    ) -> Result<(), CryptoError> {
        ed25519_dalek::VerifyingKey::from_bytes(public)
            .map_err(|_| CryptoError::PublicKey)?
            .verify_strict(message, &ed25519_dalek::Signature::from_bytes(signature))
            .map_err(|_| CryptoError::Signature)
    }

    #[test]
    fn names_round_trip() {
        for label in SealLabel::ALL {
            assert_eq!(SealLabel::from_name(label.as_str()), Some(label));
        }
        for label in MailLabel::ALL {
            assert_eq!(MailLabel::from_name(label.as_str()), Some(label));
        }
        for label in SignLabel::ALL {
            assert_eq!(SignLabel::from_name(label.as_str()), Some(label));
        }
        for kind in KeyKind::ALL {
            assert_eq!(KeyKind::from_name(kind.as_str()), Some(kind));
        }
        // A sender key's label is no SignLabel (S33).
        assert_eq!(SignLabel::from_name(CONVERSATION_MESSAGE), None);
    }

    #[test]
    fn seed_rng_starts_with_the_seed_and_goes_on_deterministically() {
        let mut rng = SeedRng::new([9; 32]);
        let mut first = [0; 32];
        rng.try_fill_bytes(&mut first).unwrap();
        assert_eq!(first, [9; 32]);
        let mut more = [0; 40];
        rng.try_fill_bytes(&mut more).unwrap();
        let mut again = SeedRng::new([9; 32]);
        let mut both = [0; 72];
        again.try_fill_bytes(&mut both).unwrap();
        assert_eq!(&both[32..], &more[..]);
        assert_ne!(&more[..32], &[9; 32][..]);
    }

    #[test]
    fn seals_are_deterministic_in_their_seeds() {
        let library = SealKey::from_seed([1; 32]);
        let a = seal(&library.public(), 1, SealLabel::Grant, b"c", b"x", [2; 32]).unwrap();
        let b = seal(&library.public(), 1, SealLabel::Grant, b"c", b"x", [2; 32]).unwrap();
        let c = seal(&library.public(), 1, SealLabel::Grant, b"c", b"x", [3; 32]).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), SEALED_HEADER_LEN + 1 + TAG_LEN);
    }

    #[test]
    fn a_seal_opens_only_with_its_key_label_and_context() {
        let library = SealKey::from_seed([1; 32]);
        let other = SealKey::from_seed([7; 32]);
        let sealed = seal(
            &library.public(),
            1,
            SealLabel::AccessRequest,
            b"ctx",
            b"x",
            [2; 32],
        )
        .unwrap();
        assert_eq!(
            open(&library, SealLabel::AccessRequest, b"ctx", &sealed).unwrap(),
            b"x"
        );
        assert_eq!(
            open(&other, SealLabel::AccessRequest, b"ctx", &sealed),
            Err(CryptoError::Open)
        );
        assert_eq!(
            open(&library, SealLabel::Grant, b"ctx", &sealed),
            Err(CryptoError::Open)
        );
        assert_eq!(
            open(&library, SealLabel::AccessRequest, b"ctz", &sealed),
            Err(CryptoError::Open)
        );
        for i in 6..sealed.len() {
            let mut bad = sealed.clone();
            bad[i] ^= 1;
            assert_eq!(
                open(&library, SealLabel::AccessRequest, b"ctx", &bad),
                Err(CryptoError::Open),
                "byte {i}"
            );
        }
    }

    #[test]
    fn a_base_seal_is_not_a_letter() {
        // One X25519 key pair as a seal key and as a mail key (from_seed never makes
        // that, S33): a Base-mode seal does not open in Auth mode and the other way
        // round.
        let (seal_key, mail_key) = (
            SealKey(Pair::from_ikm([1; 32], &[1; 32])),
            MailKey(Pair::from_ikm([1; 32], &[1; 32])),
        );
        assert_eq!(seal_key.public(), mail_key.public());
        let sender = MailKey::from_seed([3; 32]);
        let base = seal(&seal_key.public(), 1, SealLabel::Grant, b"", b"x", [2; 32]).unwrap();
        assert!(open_letter(&mail_key, &sender.public(), MailLabel::Letter, b"", &base).is_err());
        let letter = seal_letter(
            &sender,
            &mail_key.public(),
            1,
            MailLabel::Letter,
            b"",
            b"x",
            [2; 32],
        )
        .unwrap();
        assert!(open(&seal_key, SealLabel::Grant, b"", &letter).is_err());
    }

    #[test]
    fn a_letter_opens_only_from_its_sender() {
        let (alice, bob, eve) = (
            MailKey::from_seed([1; 32]),
            MailKey::from_seed([2; 32]),
            MailKey::from_seed([4; 32]),
        );
        let sealed = seal_letter(
            &alice,
            &bob.public(),
            5,
            MailLabel::Letter,
            b"ids",
            b"hi",
            [3; 32],
        )
        .unwrap();
        assert_eq!(sealed_key_id(&sealed), Ok(5));
        assert_eq!(
            open_letter(&bob, &alice.public(), MailLabel::Letter, b"ids", &sealed).unwrap(),
            b"hi"
        );
        assert!(open_letter(&bob, &eve.public(), MailLabel::Letter, b"ids", &sealed).is_err());
        assert!(open_letter(&eve, &alice.public(), MailLabel::Letter, b"ids", &sealed).is_err());
        assert!(
            open_letter(
                &bob,
                &alice.public(),
                MailLabel::ConversationKey,
                b"ids",
                &sealed
            )
            .is_err()
        );
        assert!(open_letter(&bob, &alice.public(), MailLabel::Letter, b"idz", &sealed).is_err());
    }

    #[test]
    fn small_order_public_keys_are_refused() {
        // The all-zero point and a point of order 8 (RFC 7748's list of small-order
        // u-coordinates): an all-zero shared secret, refused by HPKE.
        let zero = [0; 32];
        let mut order8 = [0; 32];
        order8[0] = 1;
        let sender = MailKey::from_seed([1; 32]);
        for bad in [zero, order8] {
            assert_eq!(
                seal(&bad, 1, SealLabel::Grant, b"", b"x", [2; 32]),
                Err(CryptoError::PublicKey)
            );
            assert_eq!(
                seal_letter(&sender, &bad, 1, MailLabel::Letter, b"", b"x", [2; 32]),
                Err(CryptoError::PublicKey)
            );
        }
    }

    #[test]
    fn a_long_context_is_an_error_not_a_panic() {
        let library = SealKey::from_seed([1; 32]);
        let long = vec![0; MAX_CONTEXT + 1];
        assert_eq!(
            seal(&library.public(), 1, SealLabel::Grant, &long, b"x", [2; 32]),
            Err(CryptoError::ContextTooLong)
        );
        assert_eq!(
            open(&library, SealLabel::Grant, &long, &[1; 80]),
            Err(CryptoError::ContextTooLong)
        );
        assert!(
            seal(
                &library.public(),
                1,
                SealLabel::Grant,
                &long[1..],
                b"x",
                [2; 32]
            )
            .is_ok()
        );
    }

    #[test]
    fn malformed_seals_are_named() {
        let library = SealKey::from_seed([1; 32]);
        let sealed = seal(&library.public(), 1, SealLabel::Grant, b"", b"", [2; 32]).unwrap();
        assert_eq!(sealed.len(), SEALED_HEADER_LEN + TAG_LEN);
        assert_eq!(sealed_key_id(&[]), Err(CryptoError::Truncated));
        assert_eq!(sealed_key_id(&[1]), Err(CryptoError::Truncated));
        assert_eq!(
            sealed_key_id(&[2, 1]),
            Err(CryptoError::UnsupportedVersion(2))
        );
        assert_eq!(
            sealed_key_id(&[1, 2]),
            Err(CryptoError::UnsupportedSuite(2))
        );
        assert_eq!(
            open(&library, SealLabel::Grant, b"", &sealed[..sealed.len() - 1]),
            Err(CryptoError::Truncated)
        );
        assert_eq!(open(&library, SealLabel::Grant, b"", &sealed).unwrap(), b"");
    }

    #[test]
    fn signatures_bind_label_message_and_key() {
        let key = SigningKey::from_seed([5; 32]);
        let other = SigningKey::from_seed([6; 32]);
        let signature = sign(&key, SignLabel::Card, b"card");
        assert_eq!(sign(&key, SignLabel::Card, b"card"), signature);
        assert_eq!(
            verify(&key.public(), SignLabel::Card, b"card", &signature),
            Ok(())
        );
        assert_eq!(
            verify(&key.public(), SignLabel::Card, b"carx", &signature),
            Err(CryptoError::Signature)
        );
        assert_eq!(
            verify(&other.public(), SignLabel::Card, b"card", &signature),
            Err(CryptoError::Signature)
        );
        assert_eq!(
            verify(&key.public(), SignLabel::HubStamp, b"card", &signature),
            Err(CryptoError::Signature)
        );
        let mut bad = signature;
        bad[63] ^= 0x10;
        assert!(verify(&key.public(), SignLabel::Card, b"card", &bad).is_err());
        assert_eq!(SigningKey::from_seed(*key.seed()).public(), key.public());
    }

    #[test]
    fn a_signing_key_cannot_sign_conversation_messages_or_the_other_way_round() {
        // The same seed as a library's signing key and as a sender key: two key pairs
        // (S33), and no label of the one verifies as the other's.
        let (signing, sender) = (
            SigningKey::from_seed([5; 32]),
            SenderKey::from_seed([5; 32]),
        );
        assert_ne!(signing.public(), sender.public());
        let message = sign_message(&sender, b"m");
        assert_eq!(verify_message(&sender.public(), b"m", &message), Ok(()));
        for label in [SignLabel::Card, SignLabel::KeyChange, SignLabel::HubStamp] {
            assert!(verify(&signing.public(), label, b"m", &message).is_err());
            let signature = sign(&signing, label, b"m");
            assert!(verify_message(&sender.public(), b"m", &signature).is_err());
        }
        assert_eq!(
            SenderKey::from_seed(*sender.seed()).public(),
            sender.public()
        );
        assert_eq!(format!("{sender:?}"), "SenderKey(..)");
    }

    #[test]
    fn small_order_signing_keys_are_refused() {
        // The identity point (y = 1) is of small order: refused by verify_strict.
        let mut identity = [0; 32];
        identity[0] = 1;
        let signature = [0; 64];
        assert!(verify(&identity, SignLabel::Card, b"", &signature).is_err());
        assert!(verify_message(&identity, b"", &signature).is_err());
    }

    #[test]
    fn seeds_round_trip_and_fingerprints_differ_by_kind() {
        let seal_key = SealKey::from_seed([8; 32]);
        assert_eq!(
            SealKey::from_seed(*seal_key.seed()).public(),
            seal_key.public()
        );
        // One seed, four kinds: four different key pairs (S33).
        let publics = [
            seal_key.public(),
            MailKey::from_seed([8; 32]).public(),
            SigningKey::from_seed([8; 32]).public(),
            SenderKey::from_seed([8; 32]).public(),
        ];
        for (i, a) in publics.iter().enumerate() {
            for b in &publics[i + 1..] {
                assert_ne!(a, b);
            }
        }
        let public = seal_key.public();
        let kinds = [
            KeyKind::Seal,
            KeyKind::Mail,
            KeyKind::Signing,
            KeyKind::Sender,
        ];
        for a in kinds {
            for b in kinds {
                assert_eq!(a == b, fingerprint(a, &public) == fingerprint(b, &public));
            }
        }
        assert_eq!(format!("{seal_key:?}"), "SealKey(..)");
    }
}
