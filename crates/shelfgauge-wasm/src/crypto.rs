//! The public-key constructions of [`shelfgauge_core::crypto`] for the hub's reader
//! app: sealing to a key, letters, signatures and fingerprints.
//!
//! The boundary carries bytes and names: a private key is its 32-byte seed (kept
//! sealed by the app under the device key, handed in for one call), a public key 32
//! bytes, a label or key kind its name (`access_request`, `letter`, `card`, `seal`,
//! …). Randomness comes from the app (`crypto.getRandomValues`): a fresh 32-byte seed
//! for every new key and every seal. A failure throws an `Error` whose message is a
//! stable code: one of [`shelfgauge_core::crypto::CryptoError::code`], or `length` (a
//! seed, key or signature of another length) or `label` (an unknown label or kind).

use shelfgauge_core::crypto::{
    self, CryptoError, KeyKind, MailKey, MailLabel, PUBLIC_KEY_LEN, SEED_LEN, SIGNATURE_LEN,
    SealKey, SealLabel, SenderKey, SignLabel, SigningKey,
};
use wasm_bindgen::prelude::*;

/// Why a call was refused before or in the core: the error's code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A seed, key or signature of another length.
    Length,
    /// An unknown label or key kind.
    Label,
    /// The core's refusal.
    Crypto(&'static str),
}

impl Refusal {
    /// The code thrown to the app.
    pub fn code(self) -> &'static str {
        match self {
            Self::Length => "length",
            Self::Label => "label",
            Self::Crypto(code) => code,
        }
    }
}

impl From<CryptoError> for Refusal {
    fn from(error: CryptoError) -> Self {
        Self::Crypto(error.code())
    }
}

fn thrown<T>(result: Result<T, Refusal>) -> Result<T, JsError> {
    result.map_err(|refusal| JsError::new(refusal.code()))
}

fn bytes<const N: usize>(data: &[u8]) -> Result<[u8; N], Refusal> {
    data.try_into().map_err(|_| Refusal::Length)
}

fn seed(data: &[u8]) -> Result<[u8; SEED_LEN], Refusal> {
    bytes(data)
}

fn public(data: &[u8]) -> Result<[u8; PUBLIC_KEY_LEN], Refusal> {
    bytes(data)
}

fn seal_label(name: &str) -> Result<SealLabel, Refusal> {
    SealLabel::from_name(name).ok_or(Refusal::Label)
}

fn mail_label(name: &str) -> Result<MailLabel, Refusal> {
    MailLabel::from_name(name).ok_or(Refusal::Label)
}

fn sign_label(name: &str) -> Result<SignLabel, Refusal> {
    SignLabel::from_name(name).ok_or(Refusal::Label)
}

/// The public key of the key pair of `kind` (`seal`, `mail`, `signing`, `sender`) made
/// from a 32-byte seed.
pub fn public_key_of(kind: &str, seed_bytes: &[u8]) -> Result<Vec<u8>, Refusal> {
    let seed = seed(seed_bytes)?;
    let public = match KeyKind::from_name(kind).ok_or(Refusal::Label)? {
        KeyKind::Seal => SealKey::from_seed(seed).public(),
        KeyKind::Mail => MailKey::from_seed(seed).public(),
        KeyKind::Signing => SigningKey::from_seed(seed).public(),
        KeyKind::Sender => SenderKey::from_seed(seed).public(),
    };
    Ok(public.to_vec())
}

/// The fingerprint (16 bytes) of a public key of `kind`.
pub fn fingerprint_of(kind: &str, public_bytes: &[u8]) -> Result<Vec<u8>, Refusal> {
    let kind = KeyKind::from_name(kind).ok_or(Refusal::Label)?;
    Ok(crypto::fingerprint(kind, &public(public_bytes)?).to_vec())
}

/// [`crypto::seal`] with names and byte slices.
pub fn seal_to(
    recipient: &[u8],
    key_id: u32,
    label: &str,
    context: &[u8],
    plaintext: &[u8],
    ephemeral: &[u8],
) -> Result<Vec<u8>, Refusal> {
    Ok(crypto::seal(
        &public(recipient)?,
        key_id,
        seal_label(label)?,
        context,
        plaintext,
        seed(ephemeral)?,
    )?)
}

/// [`crypto::open`] with the seal key's seed.
pub fn open_sealed(
    key_seed: &[u8],
    label: &str,
    context: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, Refusal> {
    let key = SealKey::from_seed(seed(key_seed)?);
    Ok(crypto::open(&key, seal_label(label)?, context, sealed)?)
}

/// [`crypto::seal_letter`] with the sender's mail key seed.
pub fn seal_letter_from(
    sender_seed: &[u8],
    recipient: &[u8],
    key_id: u32,
    label: &str,
    context: &[u8],
    plaintext: &[u8],
    ephemeral: &[u8],
) -> Result<Vec<u8>, Refusal> {
    let sender = MailKey::from_seed(seed(sender_seed)?);
    Ok(crypto::seal_letter(
        &sender,
        &public(recipient)?,
        key_id,
        mail_label(label)?,
        context,
        plaintext,
        seed(ephemeral)?,
    )?)
}

/// [`crypto::open_letter`] with the recipient's mail key seed.
pub fn open_letter_to(
    key_seed: &[u8],
    sender: &[u8],
    label: &str,
    context: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, Refusal> {
    let key = MailKey::from_seed(seed(key_seed)?);
    Ok(crypto::open_letter(
        &key,
        &public(sender)?,
        mail_label(label)?,
        context,
        sealed,
    )?)
}

/// [`crypto::sign`] with the signing key's seed.
pub fn sign_with(key_seed: &[u8], label: &str, message: &[u8]) -> Result<Vec<u8>, Refusal> {
    let key = SigningKey::from_seed(seed(key_seed)?);
    Ok(crypto::sign(&key, sign_label(label)?, message).to_vec())
}

/// [`crypto::verify`] with byte slices.
pub fn verify_with(
    public_bytes: &[u8],
    label: &str,
    message: &[u8],
    signature: &[u8],
) -> Result<(), Refusal> {
    let signature: [u8; SIGNATURE_LEN] = bytes(signature)?;
    Ok(crypto::verify(
        &public(public_bytes)?,
        sign_label(label)?,
        message,
        &signature,
    )?)
}

/// [`crypto::sign_message`] with the sender key's seed.
pub fn sign_message_with(key_seed: &[u8], message: &[u8]) -> Result<Vec<u8>, Refusal> {
    let key = SenderKey::from_seed(seed(key_seed)?);
    Ok(crypto::sign_message(&key, message).to_vec())
}

/// [`crypto::verify_message`] with byte slices.
pub fn verify_message_with(
    public_bytes: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), Refusal> {
    let signature: [u8; SIGNATURE_LEN] = bytes(signature)?;
    Ok(crypto::verify_message(
        &public(public_bytes)?,
        message,
        &signature,
    )?)
}

/// The public key (32 bytes) of the key pair of `kind` (`seal`, `mail`, `signing`,
/// `sender`) made from a 32-byte seed.
#[wasm_bindgen(js_name = publicKey)]
pub fn public_key(kind: &str, seed: &[u8]) -> Result<Vec<u8>, JsError> {
    thrown(public_key_of(kind, seed))
}

/// The fingerprint (16 bytes) of a public key of `kind`, for pinning it.
#[wasm_bindgen(js_name = keyFingerprint)]
pub fn key_fingerprint(kind: &str, public: &[u8]) -> Result<Vec<u8>, JsError> {
    thrown(fingerprint_of(kind, public))
}

/// Seals `plaintext` to a public seal key (generation `key_id`) for the use `label`,
/// bound to `context`; `ephemeral` is 32 fresh random bytes of this call alone.
#[wasm_bindgen(js_name = sealTo)]
pub fn js_seal_to(
    recipient: &[u8],
    key_id: u32,
    label: &str,
    context: &[u8],
    plaintext: &[u8],
    ephemeral: &[u8],
) -> Result<Vec<u8>, JsError> {
    thrown(seal_to(
        recipient, key_id, label, context, plaintext, ephemeral,
    ))
}

/// Opens what [`js_seal_to`] sealed to the seal key of `seed`.
#[wasm_bindgen(js_name = openSealed)]
pub fn js_open_sealed(
    seed: &[u8],
    label: &str,
    context: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, JsError> {
    thrown(open_sealed(seed, label, context, sealed))
}

/// Seals a letter from the mail key of `sender_seed` to a public mail key (generation
/// `key_id`) for the use `label`, bound to `context`; `ephemeral` is 32 fresh random
/// bytes of this call alone.
#[wasm_bindgen(js_name = sealLetter)]
pub fn js_seal_letter(
    sender_seed: &[u8],
    recipient: &[u8],
    key_id: u32,
    label: &str,
    context: &[u8],
    plaintext: &[u8],
    ephemeral: &[u8],
) -> Result<Vec<u8>, JsError> {
    thrown(seal_letter_from(
        sender_seed,
        recipient,
        key_id,
        label,
        context,
        plaintext,
        ephemeral,
    ))
}

/// Opens a letter to the mail key of `seed` from the public mail key `sender`.
#[wasm_bindgen(js_name = openLetter)]
pub fn js_open_letter(
    seed: &[u8],
    sender: &[u8],
    label: &str,
    context: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, JsError> {
    thrown(open_letter_to(seed, sender, label, context, sealed))
}

/// The recipient key's generation named by a sealed message.
#[wasm_bindgen(js_name = sealedKeyId)]
pub fn sealed_key_id(sealed: &[u8]) -> Result<u32, JsError> {
    thrown(crypto::sealed_key_id(sealed).map_err(Refusal::from))
}

/// The signature (64 bytes) of `message` for the use `label` by the signing key of
/// `seed`.
#[wasm_bindgen(js_name = sign)]
pub fn js_sign(seed: &[u8], label: &str, message: &[u8]) -> Result<Vec<u8>, JsError> {
    thrown(sign_with(seed, label, message))
}

/// Checks a signature of `message` for the use `label` by a public signing key;
/// throws `signature` if it does not verify.
#[wasm_bindgen(js_name = verify)]
pub fn js_verify(
    public: &[u8],
    label: &str,
    message: &[u8],
    signature: &[u8],
) -> Result<(), JsError> {
    thrown(verify_with(public, label, message, signature))
}

/// The signature (64 bytes) of a group conversation's `message` by the sender key of
/// `seed`.
#[wasm_bindgen(js_name = signMessage)]
pub fn js_sign_message(seed: &[u8], message: &[u8]) -> Result<Vec<u8>, JsError> {
    thrown(sign_message_with(seed, message))
}

/// Checks a group conversation message's signature by a public sender key; throws
/// `signature` if it does not verify.
#[wasm_bindgen(js_name = verifyMessage)]
pub fn js_verify_message(public: &[u8], message: &[u8], signature: &[u8]) -> Result<(), JsError> {
    thrown(verify_message_with(public, message, signature))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_lengths_are_checked_before_the_core() {
        assert_eq!(public_key_of("seal", &[1; 31]), Err(Refusal::Length));
        assert_eq!(public_key_of("audience", &[1; 32]), Err(Refusal::Label));
        assert_eq!(fingerprint_of("seal", &[1; 33]), Err(Refusal::Length));
        let library = public_key_of("seal", &[1; 32]).unwrap();
        assert_eq!(
            seal_to(&library, 1, "letter", b"", b"x", &[2; 32]),
            Err(Refusal::Label)
        );
        assert_eq!(
            seal_to(&library, 1, "grant", b"", b"x", &[2; 31]),
            Err(Refusal::Length)
        );
        assert_eq!(
            seal_letter_from(&[1; 32], &library, 1, "grant", b"", b"x", &[2; 32]),
            Err(Refusal::Label)
        );
        // The sender key's label is not a signing key's.
        assert_eq!(
            sign_with(&[1; 32], "conversation_message", b""),
            Err(Refusal::Label)
        );
        assert_eq!(
            verify_with(&library, "card", b"", &[0; 63]),
            Err(Refusal::Length)
        );
    }

    #[test]
    fn round_trips_through_names() {
        let library = public_key_of("seal", &[1; 32]).unwrap();
        let sealed = seal_to(&library, 4, "grant", b"c", b"yes", &[2; 32]).unwrap();
        assert_eq!(
            open_sealed(&[1; 32], "grant", b"c", &sealed).unwrap(),
            b"yes"
        );
        assert_eq!(
            open_sealed(&[1; 32], "grant", b"d", &sealed),
            Err(Refusal::Crypto("open"))
        );
        let (alice, bob) = (
            public_key_of("mail", &[3; 32]).unwrap(),
            public_key_of("mail", &[5; 32]).unwrap(),
        );
        let letter = seal_letter_from(&[3; 32], &bob, 1, "letter", b"", b"hi", &[6; 32]).unwrap();
        assert_eq!(
            open_letter_to(&[5; 32], &alice, "letter", b"", &letter).unwrap(),
            b"hi"
        );
        let signing = public_key_of("signing", &[7; 32]).unwrap();
        let signature = sign_with(&[7; 32], "card", b"m").unwrap();
        assert_eq!(verify_with(&signing, "card", b"m", &signature), Ok(()));
        assert_eq!(
            verify_with(&signing, "key_change", b"m", &signature),
            Err(Refusal::Crypto("signature"))
        );
        let sender = public_key_of("sender", &[8; 32]).unwrap();
        let signature = sign_message_with(&[8; 32], b"m").unwrap();
        assert_eq!(verify_message_with(&sender, b"m", &signature), Ok(()));
        assert_eq!(fingerprint_of("seal", &library).unwrap().len(), 16);
    }
}
