//! Interop vectors of a library's published keys, key changes and card (V3 Phase 48,
//! `shelfgauge_core::card`): `tests/fixtures/card/card.json`, regenerated with
//! `SHELFGAUGE_WRITE_VECTORS=1` only after a format change. The reader app judges the
//! same lookups in a browser (`.debug/TESTS/hub_interop.mjs`, the WASM binding
//! `judgeLookup`); here the core and the binding are checked natively.

use std::path::PathBuf;

use serde_json::{Value, json};
use shelfgauge_core::card::{
    Binding, Card, Found, KeyChange, KeySet, Pin, Signed, SignedJson, Verdict, judge,
};
use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};

const HUB: &str = "hub.example.org";
const LIBRARY: &str = "00112233445566778899aabbccddeeff";
const HANDLE: &str = "smiths";
const ADDRESS: &str = "smiths@hub.example.org";

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/card")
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

fn keys(generation: u32, first: u8) -> (KeySet, SigningKey) {
    let signing = SigningKey::from_seed(seed(first));
    let set = KeySet::of(
        generation,
        &SealKey::from_seed(seed(first)),
        &MailKey::from_seed(seed(first)),
        &signing,
    );
    (set, signing)
}

fn card(generation: u32) -> Card {
    Card {
        at: 1_800_000_000,
        generation,
        handle: HANDLE.into(),
        hub: HUB.into(),
        library: LIBRARY.into(),
        mode: "closed".into(),
        name: "The Smiths".into(),
        description: "Old books of a family.".into(),
        languages: vec!["en".into(), "ru".into()],
        ..Card::default()
    }
}

fn found(keys: Option<&KeySet>, card: Option<&Signed>, changes: &[&Signed]) -> Found {
    Found {
        library: LIBRARY.into(),
        handle: HANDLE.into(),
        keys: keys.cloned(),
        card: card.map(SignedJson::from),
        changes: changes.iter().map(|c| SignedJson::from(*c)).collect(),
    }
}

/// Every vector: the documents and the lookups with their verdicts.
fn vectors() -> Value {
    let (k1, s1) = keys(1, 0x10);
    let (k2, s2) = keys(2, 0x20);
    let (k3, s3) = keys(3, 0x30);
    let (k3x, s3x) = keys(3, 0x40);
    let here = Binding {
        library: LIBRARY,
        hub: HUB,
    };
    let card1 = card(1).sign(&s1);
    let renamed1 = Card {
        name: "The Smith Family".into(),
        ..card(1)
    }
    .sign(&s1);
    let on_request1 = Card {
        mode: "on_request".into(),
        ..card(1)
    }
    .sign(&s1);
    let card3 = card(3).sign(&s3);
    let card3x = card(3).sign(&s3x);
    let c12 = KeyChange::sign(&s1, &k1, &k2, &here, 1_800_000_100);
    let c23 = KeyChange::sign(&s2, &k2, &k3, &here, 1_800_000_200);
    let first = found(Some(&k1), Some(&card1), &[]);
    let pin1 = judge(&first, ADDRESS, HUB, None, 1_800_000_050)
        .pin
        .unwrap();
    let other = Found {
        library: "ffeeddccbbaa99887766554433221100".into(),
        ..found(Some(&k1), None, &[])
    };
    let cases: Vec<(&str, Found, Option<&Pin>)> = vec![
        ("new", first.clone(), None),
        ("same", first.clone(), Some(&pin1)),
        (
            "same_renamed",
            found(Some(&k1), Some(&renamed1), &[]),
            Some(&pin1),
        ),
        (
            "same_on_request",
            found(Some(&k1), Some(&on_request1), &[]),
            Some(&pin1),
        ),
        (
            "signed_change",
            found(Some(&k3), Some(&card3), &[&c12, &c23]),
            Some(&pin1),
        ),
        (
            "gap_in_the_chain",
            found(Some(&k3), Some(&card3), &[&c23]),
            Some(&pin1),
        ),
        (
            "unsigned_reset",
            found(Some(&k3x), Some(&card3x), &[&c12, &c23]),
            Some(&pin1),
        ),
        (
            "card_of_other_keys",
            found(Some(&k1), Some(&card3), &[]),
            Some(&pin1),
        ),
        ("other_library", other, Some(&pin1)),
        ("no_keys", found(None, None, &[]), Some(&pin1)),
    ];
    let now = 1_800_000_300;
    let cases: Vec<Value> = cases
        .into_iter()
        .map(|(name, found, pin)| {
            let judged = judge(&found, ADDRESS, HUB, pin, now);
            json!({
                "name": name,
                "found": found,
                "pin": pin,
                "verdict": judged.verdict.code(),
                "at": match judged.verdict { Verdict::SignedChange { at } => Some(at), _ => None },
                "card_name": judged.card.map(|c| c.name),
                "pin_generation": judged.pin.as_ref().map(|p| p.generation),
                "pin_updated_at": judged.pin.map(|p| p.updated_at),
            })
        })
        .collect();
    json!({
        "hub": HUB,
        "library": LIBRARY,
        "address": ADDRESS,
        "now": now,
        "keys": [
            { "seed": hex(&seed(0x10)), "set": k1 },
            { "seed": hex(&seed(0x20)), "set": k2 },
            { "seed": hex(&seed(0x30)), "set": k3 },
        ],
        "card": { "data": hex(&card1.data), "signature": hex(&card1.signature) },
        "change": { "data": hex(&c12.data), "signature": hex(&c12.signature) },
        "cases": cases,
    })
}

#[test]
fn the_card_and_key_change_vectors_hold() {
    let v = vectors();
    check_vector("card.json", &v);
    let verdicts: Vec<&str> = (v["cases"].as_array().unwrap().iter())
        .map(|c| c["verdict"].as_str().unwrap())
        .collect();
    assert_eq!(
        verdicts,
        [
            "new",
            "same",
            "same",
            "same",
            "signed_change",
            "changed",
            "changed",
            "changed",
            "other_library",
            "no_keys"
        ]
    );
}

#[test]
fn the_reader_apps_binding_judges_as_the_core() {
    let v = vectors();
    let now = v["now"].as_i64().unwrap();
    for case in v["cases"].as_array().unwrap() {
        let pin = match &case["pin"] {
            Value::Null => String::new(),
            pin => pin.to_string(),
        };
        let out =
            shelfgauge_wasm::card::judge_json(&case["found"].to_string(), ADDRESS, HUB, &pin, now)
                .unwrap();
        let out: Value = serde_json::from_str(&out).unwrap();
        let name = &case["name"];
        assert_eq!(out["verdict"], case["verdict"], "{name}");
        assert_eq!(out["card"]["name"], case["card_name"], "{name}");
        assert_eq!(out["pin"]["generation"], case["pin_generation"], "{name}");
        assert_eq!(out["pin"]["updated_at"], case["pin_updated_at"], "{name}");
        if !case["at"].is_null() {
            assert_eq!(out["at"], case["at"], "{name}");
        }
    }
    assert_eq!(
        shelfgauge_wasm::card::judge_json("{}", ADDRESS, HUB, "", now),
        Err("found")
    );
    assert_eq!(
        shelfgauge_wasm::card::normalize_hub("Hub.Example.org").as_deref(),
        Some(HUB)
    );
}
