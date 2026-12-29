//! Requests for a library's catalog for the hub's reader app (V3 Phase 50), with
//! [`shelfgauge_core::access`]: sealing a request to the library, opening its answer
//! with the request's one-time key and the messages under the grant key; sealing a
//! request for a book (V3 Phase 52). Ids are the 32 hex digits the hub uses; JSON
//! strings out.

use serde_json::json;
use shelfgauge_core::access::{
    self as core, Binding, BookRequest, Form, Request, form, open_answer, open_message,
    seal_book_request, seal_request, token_hash,
};
use shelfgauge_core::crypto::SealKey;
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

/// [`js_seal_request`] natively.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::SealKey;
///
/// let library = SealKey::from_seed([1; 32]);
/// let id = "00112233445566778899aabbccddeeff";
/// let sealed = shelfgauge_wasm::access::seal_request_bytes(
///     &library.public(), 1, id, id, "r1", &[2; 32], &"A".repeat(43), "Olga", "", &[3; 32], false,
/// )
/// .unwrap();
/// assert_eq!(shelfgauge_core::crypto::sealed_key_id(&sealed), Ok(1));
/// ```
///
/// Between hubs (`between_hubs`) both ids are network ids ([`network_id_text`]).
#[allow(clippy::too_many_arguments)]
pub fn seal_request_bytes(
    library_key: &[u8],
    generation: u32,
    library: &str,
    requester: &str,
    request_id: &str,
    one_time_public: &[u8],
    reply: &str,
    name: &str,
    message: &str,
    ephemeral: &[u8],
    between_hubs: bool,
) -> Result<Vec<u8>, &'static str> {
    let (library, requester) = (id16(library)?, id16(requester)?);
    let request = Request::new(
        &bytes32(one_time_public, "one-time key")?,
        reply,
        name,
        Some(message),
    );
    let binding = Binding {
        library: &library,
        requester: &requester,
        request_id,
        between_hubs,
    };
    seal_request(
        &bytes32(library_key, "library key")?,
        generation,
        &binding,
        &request,
        bytes32(ephemeral, "ephemeral")?,
    )
    .map_err(|e| match e {
        core::AccessError::Format("name") => "name",
        core::AccessError::Format("message") => "message",
        _ => "request",
    })
}

/// [`js_open_answer`] natively.
pub fn open_answer_json(
    one_time_seed: &[u8],
    library: &str,
    requester: &str,
    request_id: &str,
    sealed: &[u8],
    between_hubs: bool,
) -> Result<String, &'static str> {
    let (library, requester) = (id16(library)?, id16(requester)?);
    let key = SealKey::from_seed(bytes32(one_time_seed, "seed")?);
    let binding = Binding {
        library: &library,
        requester: &requester,
        request_id,
        between_hubs,
    };
    let answer = open_answer(&key, &binding, sealed).map_err(|_| "open")?;
    Ok(serde_json::to_string(&answer).expect("serializable"))
}

/// [`js_open_message`] natively.
pub fn open_message_json(
    grant_key: &[u8],
    library: &str,
    requester: &str,
    sealed: &[u8],
    between_hubs: bool,
) -> Result<String, &'static str> {
    let (library, requester) = (id16(library)?, id16(requester)?);
    let message = open_message(
        &bytes32(grant_key, "grant key")?,
        &core::Ends {
            library: &library,
            requester: &requester,
            between_hubs,
        },
        sealed,
    )
    .map_err(|_| "open")?;
    // `audience_key`, `receipt` and `lent_book` messages are checked here (their
    // policy in the core): the reader keeps what they carry.
    let broken = match message.kind.as_str() {
        core::AUDIENCE_KEY => message.audience().is_none(),
        core::RECEIPT => message.as_receipt().is_none(),
        core::LENT_BOOK => message.as_lent_book().is_none(),
        _ => false,
    };
    if broken {
        return Err("message");
    }
    Ok(serde_json::to_string(&message).expect("serializable"))
}

/// [`js_seal_book_request`] natively.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::crypto::SealKey;
///
/// let library = SealKey::from_seed([1; 32]);
/// let id = "00112233445566778899aabbccddeeff";
/// let sealed = shelfgauge_wasm::access::seal_book_request_bytes(
///     &library.public(), 1, id, id, "b1", id, 5, &[3; 32], false,
/// )
/// .unwrap();
/// assert_eq!(shelfgauge_core::crypto::sealed_key_id(&sealed), Ok(1));
/// ```
#[allow(clippy::too_many_arguments)]
pub fn seal_book_request_bytes(
    library_key: &[u8],
    generation: u32,
    library: &str,
    requester: &str,
    request_id: &str,
    book: &str,
    at: i64,
    ephemeral: &[u8],
    between_hubs: bool,
) -> Result<Vec<u8>, &'static str> {
    let (library, requester) = (id16(library)?, id16(requester)?);
    let binding = Binding {
        library: &library,
        requester: &requester,
        request_id,
        between_hubs,
    };
    let request = BookRequest {
        book: book.to_owned(),
        at,
    };
    seal_book_request(
        &bytes32(library_key, "library key")?,
        generation,
        &binding,
        &request,
        bytes32(ephemeral, "ephemeral")?,
    )
    .map_err(|_| "request")
}

/// Seals a request for book `book` (the audience catalog's id, hex) of the library
/// `library` to its seal key `library_key` of `generation`, as the mailbox record
/// `request_id` of `requester`, asked at `at` (Unix seconds); `ephemeral` is 32 fresh
/// random bytes. Throws `request` when an id is not valid.
#[allow(clippy::too_many_arguments)]
#[wasm_bindgen(js_name = sealBookRequest)]
pub fn js_seal_book_request(
    library_key: &[u8],
    generation: u32,
    library: &str,
    requester: &str,
    request_id: &str,
    book: &str,
    at: f64,
    ephemeral: &[u8],
    between_hubs: bool,
) -> Result<Vec<u8>, JsError> {
    seal_book_request_bytes(
        library_key,
        generation,
        library,
        requester,
        request_id,
        book,
        at as i64,
        ephemeral,
        between_hubs,
    )
    .map_err(JsError::new)
}

/// Seals an access request to the library's seal key `library_key` of `generation`:
/// the library `library` and the requester `requester` (ids), the request's record id,
/// the one-time public key, the reply token's bearer text, the name and an optional
/// message (empty for none); `ephemeral` is 32 fresh random bytes. Throws `name` or
/// `message` when one is too long (or the name empty), `request` otherwise.
#[allow(clippy::too_many_arguments)]
#[wasm_bindgen(js_name = sealAccessRequest)]
pub fn js_seal_request(
    library_key: &[u8],
    generation: u32,
    library: &str,
    requester: &str,
    request_id: &str,
    one_time_public: &[u8],
    reply: &str,
    name: &str,
    message: &str,
    ephemeral: &[u8],
    between_hubs: bool,
) -> Result<Vec<u8>, JsError> {
    seal_request_bytes(
        library_key,
        generation,
        library,
        requester,
        request_id,
        one_time_public,
        reply,
        name,
        message,
        ephemeral,
        between_hubs,
    )
    .map_err(JsError::new)
}

/// Opens the library's answer to the request `request_id` with the request's
/// one-time seed: JSON `{answer, at, grant?: {grant_key, read_token, audience, rules,
/// pattern}}`. Throws `open` when it is not that answer.
#[wasm_bindgen(js_name = openAccessAnswer)]
pub fn js_open_answer(
    one_time_seed: &[u8],
    library: &str,
    requester: &str,
    request_id: &str,
    sealed: &[u8],
    between_hubs: bool,
) -> Result<String, JsError> {
    open_answer_json(
        one_time_seed,
        library,
        requester,
        request_id,
        sealed,
        between_hubs,
    )
    .map_err(JsError::new)
}

/// Opens a message of the library under the grant key: JSON `{kind, n, at, …}`
/// (`audience_key` with `key_id` and `key`; `receipt` with `request`, `book`, `state`,
/// `reason?`; `lent_book` with `request`, `book`, `publication`, `book_key`,
/// `content_key`, `format_version`, `title`, `authors`, `expires_at`; each checked).
/// Throws `open` when it is not one under this key, `message` when one of those
/// kinds breaks its policy.
#[wasm_bindgen(js_name = openAccessMessage)]
pub fn js_open_message(
    grant_key: &[u8],
    library: &str,
    requester: &str,
    sealed: &[u8],
    between_hubs: bool,
) -> Result<String, JsError> {
    open_message_json(grant_key, library, requester, sealed, between_hubs).map_err(JsError::new)
}

/// The form of an `inbox` record: `answer`, `message`, or `""` (something else).
#[wasm_bindgen(js_name = accessForm)]
pub fn js_form(data: &[u8]) -> String {
    match form(data) {
        Some(Form::Answer) => "answer",
        Some(Form::Message) => "message",
        None => "",
    }
    .to_owned()
}

/// [`js_network_id`] natively.
///
/// # Examples
///
/// ```
/// let id = shelfgauge_wasm::access::network_id_text("hub.example.org", &"07".repeat(16));
/// assert_eq!(id.as_deref(), Ok("9272574f723de5cb8bbad109eae377d1"));
/// ```
pub fn network_id_text(hub: &str, id: &str) -> Result<String, &'static str> {
    let id = shelfgauge_core::network::network_id(hub, &id16(id)?);
    Ok(id.iter().map(|b| format!("{b:02x}")).collect())
}

/// What a party of another hub is kept and compared by (V3 Phase 58): a hash of the hub's
/// name `hub` and the party's id `id` there (hex), as hex. With `between_hubs` the
/// functions here and of letters take these ids of both parties. Throws `not an id`.
#[wasm_bindgen(js_name = networkId)]
pub fn js_network_id(hub: &str, id: &str) -> Result<String, JsError> {
    network_id_text(hub, id).map_err(JsError::new)
}

/// The SHA-256 of a token's bearer text (what the hub keeps of it).
#[wasm_bindgen(js_name = tokenHash)]
pub fn js_token_hash(text: &str) -> Vec<u8> {
    token_hash(text).to_vec()
}

/// The limits of a request's name and message, as JSON `{name, message}`.
#[wasm_bindgen(js_name = accessLimits)]
pub fn js_limits() -> String {
    json!({ "name": core::MAX_NAME_CHARS, "message": core::MAX_MESSAGE_CHARS }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIB: &str = "000102030405060708090a0b0c0d0e0f";
    const PERSON: &str = "f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff";

    #[test]
    fn a_request_and_its_answer_round_trip() {
        for between_hubs in [false, true] {
            round_trip(between_hubs);
        }
    }

    fn round_trip(between_hubs: bool) {
        let library = SealKey::from_seed([1; 32]);
        let one_time = SealKey::from_seed([2; 32]);
        let reply = shelfgauge_core::access::token_text(&[3; 32]);
        let sealed = seal_request_bytes(
            &library.public(),
            4,
            LIB,
            PERSON,
            "r1",
            &one_time.public(),
            &reply,
            "Olga",
            "",
            &[5; 32],
            between_hubs,
        )
        .unwrap();
        let binding = Binding {
            library: &id16(LIB).unwrap(),
            requester: &id16(PERSON).unwrap(),
            request_id: "r1",
            between_hubs,
        };
        let request = shelfgauge_core::access::open_request(&library, &binding, &sealed).unwrap();
        assert_eq!((request.name.as_str(), request.message), ("Olga", None));
        let answer = shelfgauge_core::access::Answer {
            answer: "declined".into(),
            at: 9,
            grant: None,
        };
        let sealed =
            shelfgauge_core::access::seal_answer(&one_time.public(), &binding, &answer, [6; 32])
                .unwrap();
        assert_eq!(js_form(&sealed), "answer");
        let json = open_answer_json(&[2; 32], LIB, PERSON, "r1", &sealed, between_hubs).unwrap();
        assert!(json.contains(r#""answer":"declined""#), "{json}");
        // A record within a hub is none between hubs, and the other way round.
        assert_eq!(
            open_answer_json(&[2; 32], LIB, PERSON, "r1", &sealed, !between_hubs),
            Err("open")
        );
        assert_eq!(
            open_answer_json(&[2; 32], LIB, PERSON, "r2", &sealed, between_hubs),
            Err("open")
        );
        assert_eq!(
            seal_request_bytes(
                &library.public(),
                4,
                LIB,
                PERSON,
                "r1",
                &one_time.public(),
                &reply,
                "",
                "",
                &[5; 32],
                between_hubs,
            ),
            Err("name")
        );
        assert_eq!(id16("xyz"), Err("not an id"));
    }
}
