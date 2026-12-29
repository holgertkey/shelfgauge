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
use shelfgauge_core::network::network_id;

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
        group: None,
        extra: BTreeMap::new(),
    };
    let envelope = Envelope {
        sender: &sender,
        recipient: &recipient,
        between_hubs: false,
    };
    let sealed = seal(&olga, &ivan.public(), 5, &envelope, &letter, seed(3)).unwrap();
    assert_eq!(sealed_key_id(&sealed), Ok(5));
    assert_eq!(
        open(&ivan, &olga.public(), &envelope, &letter.id, &sealed).unwrap(),
        letter
    );
    // V3 Phase 58.2: the same letter between two hubs.
    let (from_hub, to_hub) = ("hub.example.org", "books.example.net");
    let (from, to) = (
        network_id(from_hub, &sender),
        network_id(to_hub, &recipient),
    );
    let between = Envelope {
        sender: &from,
        recipient: &to,
        between_hubs: true,
    };
    let sealed_between = seal(&olga, &ivan.public(), 5, &between, &letter, seed(3)).unwrap();
    assert_eq!(
        open(&ivan, &olga.public(), &between, &letter.id, &sealed_between).unwrap(),
        letter
    );
    let within = Envelope {
        between_hubs: false,
        ..between
    };
    assert!(open(&ivan, &olga.public(), &within, &letter.id, &sealed_between).is_err());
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
        "between_hubs": {
            "description": "The same letter between two hubs (V3 Phase 58.2): both ids are network ids (shelfgauge_core::network::network_id of the hub's name and the id there), and the context ends with '\\0between hubs'.",
            "sender_hub": from_hub,
            "recipient_hub": to_hub,
            "sender": hex(&from),
            "recipient": hex(&to),
            "context": hex(&shelfgauge_core::network::context(&from, &to, &letter.id)),
            "sealed": hex(&sealed_between),
        },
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
        group: None,
        extra: BTreeMap::new(),
    };
    let envelope = Envelope {
        sender: &library,
        recipient: &person,
        between_hubs: false,
    };
    let sealed = seal(&smiths, &olga.public(), 1, &envelope, &letter, seed(4)).unwrap();
    let opened = open(&olga, &smiths.public(), &envelope, "reply1", &sealed).unwrap();
    assert!(opened.by_person);
    assert_eq!(opened.reply_to.as_deref(), Some("asked1"));
}

#[test]
fn a_group_invite_and_passes_match_their_vectors() {
    // V3 Phase 53.1: an invite (the group's secret and the list, from the starter) and
    // the passes every member works out from the secret, as the hub keeps them.
    use shelfgauge_core::group::{
        self, Group, INVITE, List, Member, MemberKey, pass, pass_hash, pass_text, secret_text,
    };
    let ids: [[u8; 16]; 3] = [
        std::array::from_fn(|i| i as u8),
        std::array::from_fn(|i| 0xf0 | i as u8),
        std::array::from_fn(|i| 0x50 + i as u8),
    ];
    let personals = [seed(1), seed(2), seed(5)];
    let keys: Vec<MailKey> = personals.iter().map(mail_key).collect();
    let b64 = |bytes: &[u8]| {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    };
    let secret = seed(0x60);
    let members: Vec<Member> = ["olga.smiths", "ivan.smiths", "juri.brothers"]
        .iter()
        .zip(&ids)
        .zip(&keys)
        .map(|((address, id), key)| Member {
            account: group::account_hex(id),
            address: (*address).into(),
            mail: MemberKey {
                generation: 1,
                public: b64(&key.public()),
            },
            extra: BTreeMap::new(),
        })
        .collect();
    let invite = Letter {
        id: "Gi3-x_9InviteId0000000".into(),
        at: 1_765_000_000,
        from: From {
            name: "Olga".into(),
            extra: BTreeMap::new(),
        },
        text: "Readers of Melville\nShall we read it together?".into(),
        attachments: vec![],
        auto: false,
        by_person: false,
        reply_to: None,
        quote: None,
        group: Some(Group {
            id: "Gg3-x_9GroupId00000000".into(),
            version: 1,
            mark: Some(INVITE.into()),
            secret: Some(secret_text(&secret)),
            list: Some(List {
                name: "Readers of Melville".into(),
                starter: group::account_hex(&ids[0]),
                members,
                extra: BTreeMap::new(),
            }),
            extra: BTreeMap::new(),
        }),
        extra: BTreeMap::new(),
    };
    let envelope = Envelope {
        sender: &ids[0],
        recipient: &ids[2],
        between_hubs: false,
    };
    // Groups stay on one hub (S21): not sealed between two, and left out of what comes.
    let between = Envelope {
        between_hubs: true,
        ..envelope
    };
    assert!(seal(&keys[0], &keys[2].public(), 1, &between, &invite, seed(3)).is_err());
    let context = shelfgauge_core::network::context(&ids[0], &ids[2], &invite.id);
    let forged = shelfgauge_core::crypto::seal_letter(
        &keys[0],
        &keys[2].public(),
        1,
        shelfgauge_core::crypto::MailLabel::Letter,
        &context,
        &invite.encode(),
        seed(3),
    )
    .unwrap();
    let opened = open(&keys[2], &keys[0].public(), &between, &invite.id, &forged).unwrap();
    assert_eq!(opened.group, None);
    assert_eq!(opened.text, invite.text);
    let sealed = seal(&keys[0], &keys[2].public(), 1, &envelope, &invite, seed(3)).unwrap();
    assert_eq!(
        open(&keys[2], &keys[0].public(), &envelope, &invite.id, &sealed).unwrap(),
        invite
    );
    let passes: Vec<Value> = ids
        .iter()
        .map(|id| {
            let text = pass_text(&pass(&secret, id));
            json!({
                "account": group::account_hex(id),
                "pass": text,
                "hash": hex(&pass_hash(&text)),
            })
        })
        .collect();
    let vectors = json!({
        "description": "A group conversation's invite (shelfgauge_core::group, V3 Phase 53.1): an ordinary letter (mail.json) with the field group {id, version, mark, secret, list}, sealed from the starter to the invited member. The secret is base64url without padding; a member's pass = HMAC-SHA256(key = secret, 'shelfgauge group pass v1' || 0x00 || the member's public id, 16 bytes), sent as base64url without padding; the hub keeps SHA-256 of that text.",
        "sender": hex(&ids[0]),
        "recipient": hex(&ids[2]),
        "sender_mail_public": hex(&keys[0].public()),
        "recipient_personal": hex(&personals[2]),
        "recipient_mail_seed": hex(&mail_seed(&personals[2])),
        "generation": 1,
        "secret": hex(&secret),
        "letter": serde_json::to_value(&invite).unwrap(),
        "plaintext": hex(&invite.encode()),
        "ephemeral": hex(&seed(3)),
        "sealed": hex(&sealed),
        "passes": passes,
    });
    check_vector("group.json", &vectors);
}
