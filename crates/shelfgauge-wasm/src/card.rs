//! A library's lookup judged for the hub's reader app (V3 Phase 48): the hub's answer
//! to `POST /api/lookup` against the pin the person keeps (a personal record `pin`),
//! with [`shelfgauge_core::card::judge`]. JSON strings in and out.

use serde_json::{Value, json};
use shelfgauge_core::card::{Found, Pin, Verdict, judge};
use wasm_bindgen::prelude::*;

/// [`judge_lookup`] natively: `Err` with the reason (`found` or `pin` not readable).
///
/// # Examples
///
/// ```
/// let found = r#"{"library":"00","handle":"smiths","keys":null}"#;
/// let out = shelfgauge_wasm::card::judge_json(found, "smiths@hub.example.org", "hub.example.org", "", 0).unwrap();
/// assert!(out.contains(r#""verdict":"no_keys""#));
/// ```
pub fn judge_json(
    found: &str,
    address: &str,
    hub: &str,
    pin: &str,
    now: i64,
) -> Result<String, &'static str> {
    let found: Found = serde_json::from_str(found).map_err(|_| "found")?;
    let pin: Option<Pin> = if pin.is_empty() {
        None
    } else {
        Some(serde_json::from_str(pin).map_err(|_| "pin")?)
    };
    let judged = judge(&found, address, hub, pin.as_ref(), now);
    let mut out = json!({
        "verdict": judged.verdict.code(),
        "pin": judged.pin,
        "card": judged.card.map(|c| json!({
            "name": c.name,
            "description": c.description,
            "languages": c.languages,
            "mode": c.mode,
            "at": c.at,
        })),
    });
    if let Verdict::SignedChange { at } = judged.verdict {
        out["at"] = Value::from(at);
    }
    Ok(out.to_string())
}

/// Judges the hub's lookup answer `found` (its JSON) for the full `address` on hub
/// `hub` against `pin` (the kept pin's JSON, empty for none) at `now` (Unix seconds).
/// Answers JSON `{ "verdict", "at"?, "card": { name, description, languages, mode,
/// at } | null, "pin": <the pin to keep> | null }`; `verdict` is one of `no_keys`,
/// `new`, `same`, `signed_change`, `changed`, `other_library`. Throws `found` or `pin`
/// when that JSON is not readable.
#[wasm_bindgen(js_name = judgeLookup)]
pub fn judge_lookup(
    found: &str,
    address: &str,
    hub: &str,
    pin: &str,
    now: f64,
) -> Result<String, JsError> {
    judge_json(found, address, hub, pin, now as i64).map_err(JsError::new)
}

/// The hub's name `host` normalized as addresses name it (`location.host`), or
/// `undefined` if it is not one.
#[wasm_bindgen(js_name = normalizeHub)]
pub fn normalize_hub(host: &str) -> Option<String> {
    shelfgauge_core::address::normalize_hub(host)
}
