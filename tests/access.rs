//! Interop vectors of access requests, answers and messages under a grant key (V3
//! Phase 50, `shelfgauge_core::access`): `tests/fixtures/access/access.json`,
//! regenerated with `SHELFGAUGE_WRITE_VECTORS=1` only after a format change. The
//! reader app seals requests and opens answers and messages with the same bytes
//! (`.debug/TESTS/hub_interop.mjs`).

use std::path::PathBuf;

use serde_json::{Value, json};
use shelfgauge_core::access::{
    Answer, AudienceKey, Binding, BookRequest, GRANTED, Grant, LentBook, Message, REFUSED, REMOVED,
    Receipt, Request, open_answer, open_book_request, open_message, open_request, seal_answer,
    seal_book_request, seal_message, seal_request, token_hash, token_text,
};
use shelfgauge_core::crypto::SealKey;
use shelfgauge_core::network::network_id;

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/access")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares `actual` with the committed vector file `name`; writes it instead with
/// `SHELFGAUGE_WRITE_VECTORS=1`.
fn check_vector(name: &str, actual: &Value) {
    let path = vectors_dir().join(name);
    if std::env::var_os("SHELFGAUGE_WRITE_VECTORS").is_some() {
        std::fs::create_dir_all(vectors_dir()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(actual).unwrap() + "\n").unwrap();
    }
    let expected: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        actual, &expected,
        "{name} changed: the format is not compatible any more"
    );
}

fn base64url(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn seed(first: u8) -> [u8; 32] {
    std::array::from_fn(|i| first.wrapping_add(i as u8))
}

#[test]
fn access_records_match_their_vectors() {
    let library: [u8; 16] = std::array::from_fn(|i| i as u8);
    let requester: [u8; 16] = std::array::from_fn(|i| 0xf0 | i as u8);
    let request_id = "Rq-7_x";
    let binding = Binding {
        library: &library,
        requester: &requester,
        request_id,
        between_hubs: false,
    };
    let library_key = SealKey::from_seed(seed(1));
    let one_time = SealKey::from_seed(seed(2));
    let reply = token_text(&seed(3));
    let request = Request::new(
        &one_time.public(),
        &reply,
        "Olga Ivanova",
        Some("From the reading circle — привет"),
    );
    let sealed_request =
        seal_request(&library_key.public(), 5, &binding, &request, seed(4)).unwrap();
    assert_eq!(
        open_request(&library_key, &binding, &sealed_request).unwrap(),
        request
    );

    let read_token = token_text(&seed(5));
    let grant_key = seed(6);
    let answer = Answer {
        answer: GRANTED.into(),
        at: 1_765_000_000,
        grant: Some(Grant::new(
            &grant_key,
            &read_token,
            vec![AudienceKey::new(1, &seed(8))],
        )),
    };
    let sealed_answer = seal_answer(&one_time.public(), &binding, &answer, seed(7)).unwrap();
    assert_eq!(
        open_answer(&one_time, &binding, &sealed_answer).unwrap(),
        answer
    );

    let message = Message {
        kind: REMOVED.into(),
        n: 1,
        at: 1_765_100_000,
        fields: Default::default(),
    };
    let nonce: [u8; 12] = std::array::from_fn(|i| 0x40 + i as u8);
    let sealed_message = seal_message(&grant_key, &binding.ends(), &message, nonce);
    assert_eq!(
        open_message(&grant_key, &binding.ends(), &sealed_message).unwrap(),
        message
    );

    let audience_message = Message::audience_key(2, 1_765_200_000, &AudienceKey::new(2, &seed(9)));
    let audience_nonce: [u8; 12] = std::array::from_fn(|i| 0x50 + i as u8);
    let sealed_audience_message = seal_message(
        &grant_key,
        &binding.ends(),
        &audience_message,
        audience_nonce,
    );
    assert_eq!(
        open_message(&grant_key, &binding.ends(), &sealed_audience_message)
            .unwrap()
            .audience(),
        Some(AudienceKey::new(2, &seed(9)))
    );

    // V3 Phase 52: a book request and its two answers.
    let book_request_id = "Bk-1_y";
    let book_binding = Binding {
        library: &library,
        requester: &requester,
        request_id: book_request_id,
        between_hubs: false,
    };
    let book_request = BookRequest {
        book: hex(&seed(10)[..16]),
        at: 1_765_300_000,
    };
    let sealed_book_request = seal_book_request(
        &library_key.public(),
        5,
        &book_binding,
        &book_request,
        seed(11),
    )
    .unwrap();
    assert_eq!(
        open_book_request(&library_key, &book_binding, &sealed_book_request).unwrap(),
        book_request
    );
    let receipt_message = Message::receipt(
        3,
        1_765_300_100,
        &Receipt {
            request: book_request_id.into(),
            book: book_request.book.clone(),
            state: REFUSED.into(),
            reason: Some("limit".into()),
        },
    )
    .unwrap();
    let receipt_nonce: [u8; 12] = std::array::from_fn(|i| 0x60 + i as u8);
    let sealed_receipt_message =
        seal_message(&grant_key, &binding.ends(), &receipt_message, receipt_nonce);
    let lent = LentBook {
        request: book_request_id.into(),
        book: book_request.book.clone(),
        publication: hex(&seed(12)[..16]),
        book_key: base64url(&seed(13)),
        content_key: base64url(&seed(14)[..16]),
        format_version: 2,
        title: "Война и мир".into(),
        authors: "Lev Tolstoy".into(),
        expires_at: 1_765_559_300,
    };
    let lent_message = Message::lent_book(4, 1_765_300_200, &lent).unwrap();
    let lent_nonce: [u8; 12] = std::array::from_fn(|i| 0x70 + i as u8);
    let sealed_lent_message = seal_message(&grant_key, &binding.ends(), &lent_message, lent_nonce);
    assert_eq!(
        open_message(&grant_key, &binding.ends(), &sealed_lent_message)
            .unwrap()
            .as_lent_book(),
        Some(lent)
    );

    // V3 Phase 58.1: the same request, answer and message between two hubs.
    let (library_hub, requester_hub) = ("two.example", "one.example");
    let far_library = network_id(library_hub, &library);
    let far_requester = network_id(requester_hub, &requester);
    let far = Binding {
        library: &far_library,
        requester: &far_requester,
        request_id,
        between_hubs: true,
    };
    let far_request = seal_request(&library_key.public(), 5, &far, &request, seed(4)).unwrap();
    assert_eq!(
        open_request(&library_key, &far, &far_request).unwrap(),
        request
    );
    assert!(open_request(&library_key, &binding, &far_request).is_err());
    let far_answer = seal_answer(&one_time.public(), &far, &answer, seed(7)).unwrap();
    assert_eq!(open_answer(&one_time, &far, &far_answer).unwrap(), answer);
    assert!(open_answer(&one_time, &binding, &far_answer).is_err());
    let far_message = seal_message(&grant_key, &far.ends(), &message, nonce);
    assert_eq!(
        open_message(&grant_key, &far.ends(), &far_message).unwrap(),
        message
    );
    assert!(open_message(&grant_key, &binding.ends(), &far_message).is_err());

    let vectors = json!({
        "between_hubs": {
            "library_hub": library_hub,
            "requester_hub": requester_hub,
            "library": hex(&far_library),
            "requester": hex(&far_requester),
            "sealed_request": hex(&far_request),
            "sealed_answer": hex(&far_answer),
            "sealed_message": hex(&far_message),
        },
        "library": hex(&library),
        "requester": hex(&requester),
        "request_id": request_id,
        "library_seed": hex(&seed(1)),
        "library_public": hex(&library_key.public()),
        "generation": 5,
        "one_time_seed": hex(&seed(2)),
        "one_time_public": hex(&one_time.public()),
        "reply_token": reply,
        "reply_hash": hex(&token_hash(&reply)),
        "request": serde_json::to_value(&request).unwrap(),
        "request_ephemeral": hex(&seed(4)),
        "sealed_request": hex(&sealed_request),
        "answer": serde_json::to_value(&answer).unwrap(),
        "answer_ephemeral": hex(&seed(7)),
        "sealed_answer": hex(&sealed_answer),
        "grant_key": hex(&grant_key),
        "message": serde_json::to_value(&message).unwrap(),
        "message_nonce": hex(&nonce),
        "sealed_message": hex(&sealed_message),
        "audience_message": serde_json::to_value(&audience_message).unwrap(),
        "audience_message_nonce": hex(&audience_nonce),
        "sealed_audience_message": hex(&sealed_audience_message),
        "book_request_id": book_request_id,
        "book_request": serde_json::to_value(&book_request).unwrap(),
        "book_request_ephemeral": hex(&seed(11)),
        "sealed_book_request": hex(&sealed_book_request),
        "receipt_message": serde_json::to_value(&receipt_message).unwrap(),
        "receipt_message_nonce": hex(&receipt_nonce),
        "sealed_receipt_message": hex(&sealed_receipt_message),
        "lent_message": serde_json::to_value(&lent_message).unwrap(),
        "lent_message_nonce": hex(&lent_nonce),
        "sealed_lent_message": hex(&sealed_lent_message),
    });
    check_vector("access.json", &vectors);
}
