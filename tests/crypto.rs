//! Interop vectors of the public-key constructions (`shelfgauge_core::crypto`, V3
//! Phase 47): fixed seeds → public keys, seals, letters, signatures and fingerprints,
//! plus the cases that must fail, so the hub's reader app (the same core through WASM,
//! `.debug/TESTS/hub_interop.mjs`) is checked against what the library writes. The
//! standards' own vectors (`rfc9180.json`, `rfc8032.json`) are checked by the core's
//! unit tests.

use std::path::PathBuf;

use serde_json::{Value, json};
use shelfgauge_core::crypto::{
    self, CryptoError, KeyKind, MailKey, MailLabel, SealKey, SealLabel, SenderKey, SignLabel,
    SigningKey,
};

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crypto")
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

fn seed(first: u8) -> [u8; 32] {
    std::array::from_fn(|i| first.wrapping_add(i as u8))
}

/// The error's name in the vectors.
fn error_name(error: CryptoError) -> &'static str {
    error.code()
}

#[test]
fn crypto_vectors_are_stable() {
    let library = SealKey::from_seed(seed(0x10));
    let (alice, bob) = (
        MailKey::from_seed(seed(0x30)),
        MailKey::from_seed(seed(0x50)),
    );
    let signing = SigningKey::from_seed(seed(0x70));
    let sender = SenderKey::from_seed(seed(0x90));
    let ephemeral = seed(0xb0);

    let seal_context = b"library 7 | request 0f1e2d3c";
    let request =
        "{\"note\":\"may I read your catalog? \u{043a}\u{043d}\u{0438}\u{0433}\u{0438}\"}";
    let sealed = crypto::seal(
        &library.public(),
        3,
        SealLabel::AccessRequest,
        seal_context,
        request.as_bytes(),
        ephemeral,
    )
    .unwrap();
    assert_eq!(
        crypto::open(&library, SealLabel::AccessRequest, seal_context, &sealed).unwrap(),
        request.as_bytes()
    );

    let letter_context = b"from account 12 | to account 34 | letter 5a6b7c8d";
    let letter = "Have you read this one?";
    let sealed_letter = crypto::seal_letter(
        &alice,
        &bob.public(),
        2,
        MailLabel::Letter,
        letter_context,
        letter.as_bytes(),
        ephemeral,
    )
    .unwrap();
    assert_eq!(
        crypto::open_letter(
            &bob,
            &alice.public(),
            MailLabel::Letter,
            letter_context,
            &sealed_letter
        )
        .unwrap(),
        letter.as_bytes()
    );

    let card = br#"{"name":"The Smiths' books","languages":["en","ru"]}"#;
    let card_signature = crypto::sign(&signing, SignLabel::Card, card);
    let message = b"conversation 9 | generation 1 | message 4";
    let message_signature = crypto::sign_message(&sender, message);

    // What must fail, and how.
    let mut tampered = sealed.clone();
    *tampered.last_mut().unwrap() ^= 1;
    let mut order8 = [0; 32];
    order8[0] = 1;
    let failures = [
        (
            "the seal with one bit of its tag flipped",
            crypto::open(&library, SealLabel::AccessRequest, seal_context, &tampered),
        ),
        (
            "the seal opened as a book_request",
            crypto::open(&library, SealLabel::BookRequest, seal_context, &sealed),
        ),
        (
            "the seal opened with another context",
            crypto::open(&library, SealLabel::AccessRequest, b"library 8", &sealed),
        ),
        (
            "the letter opened as from the recipient's own key",
            crypto::open_letter(
                &bob,
                &bob.public(),
                MailLabel::Letter,
                letter_context,
                &sealed_letter,
            ),
        ),
        (
            "the letter opened as a conversation_key",
            crypto::open_letter(
                &bob,
                &alice.public(),
                MailLabel::ConversationKey,
                letter_context,
                &sealed_letter,
            ),
        ),
        (
            "a seal to the small-order public key 0100…00",
            crypto::seal(&order8, 1, SealLabel::Grant, b"", b"x", ephemeral),
        ),
    ];
    let failures: Vec<Value> = failures
        .into_iter()
        .map(|(case, result)| json!({ "case": case, "error": error_name(result.unwrap_err()) }))
        .collect();
    let signature_failures = [
        (
            "the card's signature checked as a key_change",
            crypto::verify(
                &signing.public(),
                SignLabel::KeyChange,
                card,
                &card_signature,
            ),
        ),
        (
            "the card's signature checked as a conversation message",
            crypto::verify_message(&signing.public(), card, &card_signature),
        ),
        (
            "the message's signature checked as a card",
            crypto::verify(
                &sender.public(),
                SignLabel::Card,
                message,
                &message_signature,
            ),
        ),
    ];
    let signature_failures: Vec<Value> = signature_failures
        .into_iter()
        .map(|(case, result)| json!({ "case": case, "error": error_name(result.unwrap_err()) }))
        .collect();

    let fingerprint = |kind: KeyKind, public: [u8; 32]| hex(&crypto::fingerprint(kind, &public));

    check_vector(
        "crypto.json",
        &json!({
            "description": "shelfgauge's public-key constructions (shelfgauge_core::crypto). Keys from 32-byte seeds: k = HMAC-SHA256(key = seed, 'shelfgauge ' || kind || ' key v1') with kind seal, mail, signing or sender; X25519 (seal, mail) by RFC 9180's DeriveKeyPair(k) of DHKEM(X25519, HKDF-SHA256), Ed25519 (signing, sender) with k as RFC 8032's secret key. Sealing is HPKE single-shot with kem 0x0020, kdf 0x0001, aead 0x0002 (AES-256-GCM), the ephemeral seed as ikmE; Base mode to a seal key, Auth mode between two mail keys. info = 'shelfgauge ' || label || ' v1' || 0x00 || context; aad empty. Sealed = version u8 (1) || suite u8 (1) || key_id u32 BE (the recipient key's generation) || enc (32) || ciphertext and tag. A signature is Ed25519 of 'shelfgauge ' || label || ' v1' || 0x00 || message, verified strictly; a sender key signs with the label conversation_message only. Fingerprint = the first 16 bytes of SHA-256('shelfgauge key' || 0x00 || kind || 0x00 || public key).",
            "seal": {
                "label": "access_request",
                "seed": hex(library.seed()),
                "public": hex(&library.public()),
                "key_id": 3,
                "context": hex(seal_context),
                "plaintext": hex(request.as_bytes()),
                "ephemeral": hex(&ephemeral),
                "sealed": hex(&sealed),
            },
            "letter": {
                "label": "letter",
                "sender_seed": hex(alice.seed()),
                "sender_public": hex(&alice.public()),
                "recipient_seed": hex(bob.seed()),
                "recipient_public": hex(&bob.public()),
                "key_id": 2,
                "context": hex(letter_context),
                "plaintext": hex(letter.as_bytes()),
                "ephemeral": hex(&ephemeral),
                "sealed": hex(&sealed_letter),
            },
            "sign": {
                "label": "card",
                "seed": hex(signing.seed()),
                "public": hex(&signing.public()),
                "message": hex(card),
                "signature": hex(&card_signature),
            },
            "conversation_message": {
                "seed": hex(sender.seed()),
                "public": hex(&sender.public()),
                "message": hex(message),
                "signature": hex(&message_signature),
            },
            "fingerprints": {
                "seal": fingerprint(KeyKind::Seal, library.public()),
                "mail": fingerprint(KeyKind::Mail, alice.public()),
                "signing": fingerprint(KeyKind::Signing, signing.public()),
                "sender": fingerprint(KeyKind::Sender, sender.public()),
            },
            "labels": {
                "seal": ["access_request", "book_request", "cover_request", "grant"],
                "mail": ["letter", "conversation_key"],
                "sign": ["card", "key_change", "hub_stamp"],
                "sender": ["conversation_message"],
            },
            "failures": failures,
            "signature_failures": signature_failures,
        }),
    );
}

#[test]
fn every_label_has_its_name() {
    // The names in `crypto.json`'s labels are those the core binds.
    let names = |list: Vec<&str>| list.join(",");
    assert_eq!(
        names(SealLabel::ALL.map(SealLabel::as_str).into()),
        "access_request,book_request,cover_request,grant"
    );
    assert_eq!(
        names(MailLabel::ALL.map(MailLabel::as_str).into()),
        "letter,conversation_key"
    );
    assert_eq!(
        names(SignLabel::ALL.map(SignLabel::as_str).into()),
        "card,key_change,hub_stamp"
    );
}

#[test]
fn the_reader_apps_bindings_reproduce_the_vectors() {
    // `shelfgauge_wasm::crypto`, natively: what `hub_interop.mjs` checks in a browser.
    use shelfgauge_wasm::crypto as w;
    let unhex = |text: &str| -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    };
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(vectors_dir().join("crypto.json")).unwrap())
            .unwrap();
    let f = |section: &str, name: &str| unhex(v[section][name].as_str().unwrap());
    let s = "seal";
    assert_eq!(
        w::public_key_of("seal", &f(s, "seed")).unwrap(),
        f(s, "public")
    );
    let sealed = w::seal_to(
        &f(s, "public"),
        3,
        "access_request",
        &f(s, "context"),
        &f(s, "plaintext"),
        &f(s, "ephemeral"),
    )
    .unwrap();
    assert_eq!(sealed, f(s, "sealed"));
    assert_eq!(
        w::open_sealed(&f(s, "seed"), "access_request", &f(s, "context"), &sealed).unwrap(),
        f(s, "plaintext")
    );
    let l = "letter";
    let letter = w::seal_letter_from(
        &f(l, "sender_seed"),
        &f(l, "recipient_public"),
        2,
        "letter",
        &f(l, "context"),
        &f(l, "plaintext"),
        &f(l, "ephemeral"),
    )
    .unwrap();
    assert_eq!(letter, f(l, "sealed"));
    assert_eq!(
        w::open_letter_to(
            &f(l, "recipient_seed"),
            &f(l, "sender_public"),
            "letter",
            &f(l, "context"),
            &letter
        )
        .unwrap(),
        f(l, "plaintext")
    );
    assert_eq!(
        w::sign_with(&f("sign", "seed"), "card", &f("sign", "message")).unwrap(),
        f("sign", "signature")
    );
    let c = "conversation_message";
    assert_eq!(
        w::sign_message_with(&f(c, "seed"), &f(c, "message")).unwrap(),
        f(c, "signature")
    );
    assert_eq!(
        w::fingerprint_of("sender", &f(c, "public")).unwrap(),
        unhex(v["fingerprints"]["sender"].as_str().unwrap())
    );
}
