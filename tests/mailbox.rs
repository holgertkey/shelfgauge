//! Interop vectors of mailbox records (V3 Phase 49, `shelfgauge_core::mailbox`):
//! `tests/fixtures/mailbox/mailbox.json`, regenerated with
//! `SHELFGAUGE_WRITE_VECTORS=1` only after a format change. The context binds the
//! library, the stamped sender and the record id; the reader app seals the same way
//! (its binding comes with Phase 50).

use std::path::PathBuf;

use serde_json::{Value, json};
use shelfgauge_core::crypto::{SealKey, sealed_key_id};
use shelfgauge_core::mailbox::{ACCESS_REQUEST, Envelope, context, open, seal};

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mailbox")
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
fn mailbox_records_match_their_vectors() {
    let library: [u8; 16] = std::array::from_fn(|i| i as u8);
    let sender: [u8; 16] = std::array::from_fn(|i| 0xf0 | i as u8);
    let record_id = "Vb3-x_9";
    let key = SealKey::from_seed(seed(1));
    let envelope = Envelope {
        kind: ACCESS_REQUEST,
        library: &library,
        sender: &sender,
        record_id,
        between_hubs: false,
    };
    let plaintext = br#"{"note":"may I?"}"#;
    let sealed = seal(&key.public(), 3, &envelope, plaintext, seed(2)).unwrap();
    assert_eq!(sealed_key_id(&sealed), Ok(3));
    assert_eq!(open(&key, &envelope, &sealed).unwrap(), plaintext);
    let vectors = json!({
        "kind": ACCESS_REQUEST,
        "library": hex(&library),
        "sender": hex(&sender),
        "record_id": record_id,
        "context": hex(&context(&library, &sender, record_id).unwrap()),
        "seal_seed": hex(&seed(1)),
        "seal_public": hex(&key.public()),
        "generation": 3,
        "ephemeral": hex(&seed(2)),
        "plaintext": String::from_utf8(plaintext.to_vec()).unwrap(),
        "sealed": hex(&sealed),
    });
    check_vector("mailbox.json", &vectors);
}
