//! Letters for the hub's reader app (V3 Phase 53), with [`shelfgauge_core::mail`]:
//! sealing a letter and opening one. The reader keeps the personal key as a
//! non-extractable WebCrypto key and derives the mail seed itself (HMAC-SHA256 of
//! `"shelfgauge mail seed v1"`, as [`shelfgauge_core::mail::mail_seed`]); these
//! functions take that seed. Ids are the 32 hex digits the hub uses; letters are JSON.

use shelfgauge_core::crypto::MailKey;
use shelfgauge_core::group;
use shelfgauge_core::mail::{self as core, Envelope, Letter, MailError};
use wasm_bindgen::prelude::*;

fn id16(hex: &str) -> Result<[u8; 16], &'static str> {
    if hex.len() != 32 || !hex.is_ascii() {
        return Err("not an id");
    }
    let mut out = [0; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(|_| "not an id")?;
    }
    Ok(out)
}

fn bytes32(bytes: &[u8], what: &'static str) -> Result<[u8; 32], &'static str> {
    bytes.try_into().map_err(|_| what)
}

fn refusal(e: MailError) -> &'static str {
    match e {
        MailError::Format("text") => "text",
        MailError::Format("name") => "name",
        MailError::Format("attachments") => "attachments",
        MailError::Format("group starter") => "starter",
        MailError::Format(what) if what.starts_with("group") => "group",
        MailError::Format(_) => "letter",
        MailError::Crypto(_) => "open",
    }
}

/// [`js_seal_letter`] natively.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::MailKey;
///
/// let ivan = MailKey::from_seed([2; 32]);
/// let id = "00112233445566778899aabbccddeeff";
/// let letter = r#"{"id":"l1","at":1,"from":{"name":"Olga"},"text":"Hello"}"#;
/// let sealed = shelfgauge_wasm::mail::seal_letter_bytes(
///     &[1; 32], &ivan.public(), 3, id, id, letter, &[4; 32], false,
/// )
/// .unwrap();
/// let opened = shelfgauge_wasm::mail::open_letter_json(
///     &[2; 32], &MailKey::from_seed([1; 32]).public(), id, id, "l1", &sealed, false,
/// )
/// .unwrap();
/// assert!(opened.contains("Hello"));
/// ```
#[allow(clippy::too_many_arguments)]
pub fn seal_letter_bytes(
    sender_seed: &[u8],
    recipient_key: &[u8],
    generation: u32,
    sender: &str,
    recipient: &str,
    letter: &str,
    ephemeral: &[u8],
    between_hubs: bool,
) -> Result<Vec<u8>, &'static str> {
    let (sender, recipient) = (id16(sender)?, id16(recipient)?);
    let letter: Letter = serde_json::from_str(letter).map_err(|_| "letter")?;
    let key = MailKey::from_seed(bytes32(sender_seed, "seed")?);
    core::seal(
        &key,
        &bytes32(recipient_key, "recipient key")?,
        generation,
        &Envelope {
            sender: &sender,
            recipient: &recipient,
            between_hubs,
        },
        &letter,
        bytes32(ephemeral, "ephemeral")?,
    )
    .map_err(refusal)
}

/// [`js_open_letter`] natively.
pub fn open_letter_json(
    key_seed: &[u8],
    sender_key: &[u8],
    sender: &str,
    recipient: &str,
    letter_id: &str,
    sealed: &[u8],
    between_hubs: bool,
) -> Result<String, &'static str> {
    let (sender, recipient) = (id16(sender)?, id16(recipient)?);
    let key = MailKey::from_seed(bytes32(key_seed, "seed")?);
    let letter = core::open(
        &key,
        &bytes32(sender_key, "sender key")?,
        &Envelope {
            sender: &sender,
            recipient: &recipient,
            between_hubs,
        },
        letter_id,
        sealed,
    )
    .map_err(refusal)?;
    Ok(serde_json::to_string(&letter).expect("serializable"))
}

/// Seals the letter `letter` (JSON, checked) from the mail key of `sender_seed` (the
/// account `sender`, hex) to the public mail key `recipient_key` of generation
/// `generation` (the account or library `recipient`, hex); `ephemeral` is 32 fresh
/// random bytes. Between hubs (`between_hubs`) both ids are network ids (`networkId`) and a
/// letter has no `group`. Throws `text`, `name`, `attachments`, `group` (its `group` field,
/// V3 Phase 53.1) or `letter` when it is out of bounds.
#[allow(clippy::too_many_arguments)]
#[wasm_bindgen(js_name = sealMail)]
pub fn js_seal_letter(
    sender_seed: &[u8],
    recipient_key: &[u8],
    generation: u32,
    sender: &str,
    recipient: &str,
    letter: &str,
    ephemeral: &[u8],
    between_hubs: bool,
) -> Result<Vec<u8>, JsError> {
    seal_letter_bytes(
        sender_seed,
        recipient_key,
        generation,
        sender,
        recipient,
        letter,
        ephemeral,
        between_hubs,
    )
    .map_err(JsError::new)
}

/// Opens the letter `sealed` with the id `letter_id`, from the public mail key
/// `sender_key` of `sender` (hex, the hub's stamp) to `recipient` (hex), with the
/// recipient's mail seed `key_seed`; the letter as JSON. Throws `open` when it does not
/// open, `letter` or `group` when it is not a letter of this version, `starter` when it
/// carries a group's list but `sender` is not the list's starter.
#[wasm_bindgen(js_name = openMail)]
pub fn js_open_letter(
    key_seed: &[u8],
    sender_key: &[u8],
    sender: &str,
    recipient: &str,
    letter_id: &str,
    sealed: &[u8],
    between_hubs: bool,
) -> Result<String, JsError> {
    open_letter_json(
        key_seed,
        sender_key,
        sender,
        recipient,
        letter_id,
        sealed,
        between_hubs,
    )
    .map_err(JsError::new)
}

/// [`js_sealed_mail_bytes`] natively.
pub fn sealed_letter_bytes(letter: &str) -> Result<usize, &'static str> {
    let letter: Letter = serde_json::from_str(letter).map_err(|_| "letter")?;
    Ok(letter.sealed_len())
}

/// How many bytes the letter `letter` (JSON) takes sealed: what the hub measures against
/// its `[mail] max_letter_bytes`. Throws `letter` when it is not one.
#[wasm_bindgen(js_name = sealedMailBytes)]
pub fn js_sealed_mail_bytes(letter: &str) -> Result<usize, JsError> {
    sealed_letter_bytes(letter).map_err(JsError::new)
}

/// The public mail key of the mail seed `seed`.
#[wasm_bindgen(js_name = mailPublic)]
pub fn js_mail_public(seed: &[u8]) -> Result<Vec<u8>, JsError> {
    let seed = bytes32(seed, "seed").map_err(JsError::new)?;
    Ok(MailKey::from_seed(seed).public().to_vec())
}

/// The format's bounds: `{max_text_chars, max_name_chars, max_attachments,
/// group_members, group_name_chars, list_text_bytes}`.
#[wasm_bindgen(js_name = mailLimits)]
pub fn js_mail_limits() -> String {
    serde_json::json!({
        "max_text_chars": core::MAX_TEXT_CHARS,
        "max_name_chars": core::MAX_NAME_CHARS,
        "max_attachments": core::MAX_ATTACHMENTS,
        "group_members": group::MAX_MEMBERS,
        "group_name_chars": group::MAX_NAME_CHARS,
        "list_text_bytes": group::MAX_LIST_TEXT_BYTES,
    })
    .to_string()
}

/// [`js_group_secret`] natively.
pub fn group_secret_text(random: &[u8]) -> Result<String, &'static str> {
    let secret: [u8; group::SECRET_LEN] = random.try_into().map_err(|_| "secret")?;
    Ok(group::secret_text(&secret))
}

/// [`js_group_pass`] natively.
///
/// # Examples
///
/// ```
/// let secret = shelfgauge_wasm::mail::group_secret_text(&[7; 32]).unwrap();
/// let pass = shelfgauge_wasm::mail::group_pass_text(&secret, "01010101010101010101010101010101");
/// assert_eq!(pass.unwrap().len(), 43);
/// ```
pub fn group_pass_text(secret: &str, member: &str) -> Result<String, &'static str> {
    let secret = group::secret_from_text(secret).ok_or("secret")?;
    Ok(group::pass_text(&group::pass(&secret, &id16(member)?)))
}

/// A group's secret (V3 Phase 53.1) as a letter carries it, from 32 fresh random
/// bytes. Throws `secret` for another length.
#[wasm_bindgen(js_name = groupSecret)]
pub fn js_group_secret(random: &[u8]) -> Result<String, JsError> {
    group_secret_text(random).map_err(JsError::new)
}

/// The pass of the member `member` (an account's public id, hex) in the group of
/// `secret` (as the invite carries it): what the member registers at the hub at
/// **Join**, and what a letter to them carries. Throws `secret` or `not an id`.
#[wasm_bindgen(js_name = groupPass)]
pub fn js_group_pass(secret: &str, member: &str) -> Result<String, JsError> {
    group_pass_text(secret, member).map_err(JsError::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "00112233445566778899aabbccddeeff";
    const B: &str = "ffeeddccbbaa99887766554433221100";

    #[test]
    fn a_sealed_letter_opens_and_bounds_are_named() {
        let ivan = MailKey::from_seed([2; 32]);
        let olga = MailKey::from_seed([1; 32]);
        let letter = r#"{"id":"l1","at":1,"from":{"name":"Olga"},"text":"Hi","x":1}"#;
        let sealed =
            seal_letter_bytes(&[1; 32], &ivan.public(), 1, A, B, letter, &[3; 32], false).unwrap();
        assert_eq!(sealed_letter_bytes(letter), Ok(sealed.len()));
        assert_eq!(sealed_letter_bytes("{}"), Err("letter"));
        let opened =
            open_letter_json(&[2; 32], &olga.public(), A, B, "l1", &sealed, false).unwrap();
        let value: serde_json::Value = serde_json::from_str(&opened).unwrap();
        assert_eq!(value["text"], "Hi");
        assert_eq!(value["x"], 1, "unknown fields are kept");
        // Opened as another recipient or id: no.
        assert_eq!(
            open_letter_json(&[2; 32], &olga.public(), A, A, "l1", &sealed, false),
            Err("open")
        );
        let long = format!(
            r#"{{"id":"l1","at":1,"from":{{"name":"O"}},"text":"{}"}}"#,
            "x".repeat(core::MAX_TEXT_CHARS + 1)
        );
        assert_eq!(
            seal_letter_bytes(&[1; 32], &ivan.public(), 1, A, B, &long, &[3; 32], false),
            Err("text")
        );
    }

    #[test]
    fn a_group_letter_is_checked_and_its_list_comes_from_the_starter() {
        let ivan = MailKey::from_seed([2; 32]);
        let olga = MailKey::from_seed([1; 32]);
        let secret = group_secret_text(&[9; 32]).unwrap();
        assert_eq!(group_secret_text(&[9; 31]), Err("secret"));
        let key = |n: u8| group::secret_text(&[n; 32]);
        let invite = |starter: &str| {
            serde_json::json!({
                "id": "l1", "at": 1, "from": {"name": "Olga"}, "text": "Join us",
                "group": {
                    "id": "g1", "version": 1, "mark": "invite", "secret": secret,
                    "list": {
                        "name": "Melville", "starter": starter,
                        "members": [
                            {"account": A, "address": "olga.smiths", "mail": {"generation": 1, "public": key(1)}},
                            {"account": B, "address": "ivan.smiths", "mail": {"generation": 1, "public": key(2)}},
                        ],
                    },
                },
            })
            .to_string()
        };
        let sealed = seal_letter_bytes(
            &[1; 32],
            &ivan.public(),
            1,
            A,
            B,
            &invite(A),
            &[3; 32],
            false,
        )
        .unwrap();
        let opened =
            open_letter_json(&[2; 32], &olga.public(), A, B, "l1", &sealed, false).unwrap();
        assert!(opened.contains("\"mark\":\"invite\""));
        // The list names Ivan as the starter, but Olga sent it.
        let sealed = seal_letter_bytes(
            &[1; 32],
            &ivan.public(),
            1,
            A,
            B,
            &invite(B),
            &[3; 32],
            false,
        )
        .unwrap();
        assert_eq!(
            open_letter_json(&[2; 32], &olga.public(), A, B, "l1", &sealed, false),
            Err("starter")
        );
        let broken = invite(A).replace("\"version\":1", "\"version\":0");
        assert_eq!(
            seal_letter_bytes(&[1; 32], &ivan.public(), 1, A, B, &broken, &[3; 32], false),
            Err("group")
        );
        // Every member works out every other's pass from the secret.
        let pass = group_pass_text(&secret, B).unwrap();
        assert_eq!(
            pass,
            group::pass_text(&group::pass(&[9; 32], &id16(B).unwrap()))
        );
        assert_ne!(pass, group_pass_text(&secret, A).unwrap());
        assert_eq!(group_pass_text("short", B), Err("secret"));
        assert_eq!(group_pass_text(&secret, "xyz"), Err("not an id"));
    }
}
