//! Interop vectors of letters (V3 Phase 53, `shelfgauge_core::mail`):
//! `tests/fixtures/mail/mail.json`, regenerated with `SHELFGAUGE_WRITE_VECTORS=1` only
//! after a format change. The reader app derives the mail seed with WebCrypto's
//! HMAC-SHA256 from its non-extractable personal key, and seals and opens letters
//! through the WASM binding: both must give these bytes.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};
use shelfgauge_core::crypto::{MailKey, sealed_key_id};
use shelfgauge_core::mail::{Envelope, From, Letter, context, mail_key, mail_seed, open, seal};

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mail")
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

#[test]
fn letters_match_their_vectors() {
    let sender: [u8; 16] = std::array::from_fn(|i| i as u8);
    let recipient: [u8; 16] = std::array::from_fn(|i| 0xf0 | i as u8);
    let (olga_personal, ivan_personal) = (seed(1), seed(2));
    let (olga, ivan) = (mail_key(&olga_personal), mail_key(&ivan_personal));
    let letter = Letter {
        id: "Vb3-x_9LetterId0000000".into(),
        at: 1_765_000_000,
        from: From {
            name: "Olga".into(),
            extra: BTreeMap::new(),
        },
        text: "Have you read the chapter on the whale?".into(),
        attachments: vec![json!({
            "type": "quote",
            "book": {"content_key": "AAEC", "title": "Moby-Dick", "authors": ["Herman Melville"]},
            "text": "Call me Ishmael.",
            "place": "0.1.0",
        })],
        auto: false,
        by_person: false,
        reply_to: None,
        quote: None,
        extra: BTreeMap::new(),
    };
    let envelope = Envelope {
        sender: &sender,
        recipient: &recipient,
    };
    let sealed = seal(&olga, &ivan.public(), 5, &envelope, &letter, seed(3)).unwrap();
    assert_eq!(sealed_key_id(&sealed), Ok(5));
    assert_eq!(
        open(&ivan, &olga.public(), &envelope, &letter.id, &sealed).unwrap(),
        letter
    );
    let vectors = json!({
        "description": "A letter (shelfgauge_core::mail): the mail seed is HMAC-SHA256(key = personal key, 'shelfgauge mail seed v1'), the mail key MailKey::from_seed(seed) (crypto.json's kind mail). The plaintext is [1] || compact JSON, padded to the publication buckets; sealed with HPKE Auth mode, label letter, key_id the recipient's generation, context = sender id || recipient id || letter id.",
        "sender": hex(&sender),
        "recipient": hex(&recipient),
        "sender_personal": hex(&olga_personal),
        "sender_mail_seed": hex(&mail_seed(&olga_personal)),
        "sender_mail_public": hex(&olga.public()),
        "recipient_personal": hex(&ivan_personal),
        "recipient_mail_seed": hex(&mail_seed(&ivan_personal)),
        "recipient_mail_public": hex(&ivan.public()),
        "generation": 5,
        "letter": serde_json::to_value(&letter).unwrap(),
        "plaintext": hex(&letter.encode()),
        "context": hex(&context(&sender, &recipient, &letter.id).unwrap()),
        "ephemeral": hex(&seed(3)),
        "sealed": hex(&sealed),
    });
    check_vector("mail.json", &vectors);
}

#[test]
fn a_letter_from_a_library_is_sealed_with_its_mail_key() {
    // A library's reply (decision 17): its own mail key pair, its public id as the
    // sender; `by_person` marks a reply its admin wrote.
    let library: [u8; 16] = [7; 16];
    let person: [u8; 16] = [8; 16];
    let smiths = MailKey::from_seed(seed(9));
    let olga = mail_key(&seed(1));
    let letter = Letter {
        id: "reply1".into(),
        at: 1,
        from: From {
            name: "The Smiths' library".into(),
            extra: BTreeMap::new(),
        },
        text: "Yes, we have it.".into(),
        attachments: vec![],
        auto: false,
        by_person: true,
        reply_to: Some("asked1".into()),
        quote: None,
        extra: BTreeMap::new(),
    };
    let envelope = Envelope {
        sender: &library,
        recipient: &person,
    };
    let sealed = seal(&smiths, &olga.public(), 1, &envelope, &letter, seed(4)).unwrap();
    let opened = open(&olga, &smiths.public(), &envelope, "reply1", &sealed).unwrap();
    assert!(opened.by_person);
    assert_eq!(opened.reply_to.as_deref(), Some("asked1"));
}
