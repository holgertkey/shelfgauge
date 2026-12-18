//! **Export personal data** (V3 Phase 43): a person's personal records, opened on
//! their device, in one JSON file they keep; **Import** merges such a file into an
//! account (the same or another: moving between libraries is a new account and an
//! Import, S16).
//!
//! The file is an object
//!
//! ```json
//! { "format": "shelfgauge-personal-export", "version": 1,
//!   "address": "olga.smiths@hub.example", "exported_at": 1800000000,
//!   "records": [ { "kind": "annotation", "record": { ... } }, ... ] }
//! ```
//!
//! with each `record` the plaintext of a sync record as the reader keeps it
//! (`tests/fixtures/publication/record_plaintexts.json`). No hub ids and no keys of
//! the account: a record's place is its kind and its inner id ([`inner_id`]: an
//! annotation's `id`, a position's or a shelf entry's `content_key`), the same in every
//! account, so an Import works anywhere. Kinds a newer shelfgauge added are skipped
//! on reading (counted in [`Parsed::skipped`]); a newer `version` is refused.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The value of the file's `format` field.
pub const FORMAT: &str = "shelfgauge-personal-export";

/// The version this build writes and the newest it reads.
pub const VERSION: u32 = 1;

/// The record kinds of version 1 (`pin`, a library's pinned keys, since V3 Phase 48;
/// `access`, a request for another library's catalog and its grant, since V3 Phase
/// 50; `contact`, a correspondent's pinned mail key, and `letter`, a letter sent or
/// received, since V3 Phase 53; `star`, a starred letter, since V3 Phase 53.2: an
/// older Import skips them as a newer build's kinds).
pub const KINDS: [&str; 9] = [
    "access",
    "annotation",
    "contact",
    "group",
    "letter",
    "pin",
    "position",
    "shelf_item",
    "star",
];

/// The largest file read (bytes): far above a person's notes, small enough for a
/// phone's memory.
pub const MAX_LEN: usize = 64 * 1024 * 1024;

/// Why a file is not an export this build reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExportError {
    /// Not JSON, or not of this shape.
    #[error("this is not a shelfgauge export of personal data")]
    NotAnExport,
    /// Made by a newer shelfgauge.
    #[error("this export was made by a newer shelfgauge (version {0})")]
    NewerVersion(u32),
    /// Larger than [`MAX_LEN`].
    #[error("this file is too large for an export of personal data")]
    TooLarge,
    /// A record of a known kind without its inner id or `updated_at`.
    #[error("a {0} in this export is damaged")]
    BadRecord(String),
}

/// One record of an export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// One of [`KINDS`] (or a newer build's kind).
    pub kind: String,
    /// The record's plaintext as a JSON object.
    pub record: Value,
}

/// An export file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Export {
    /// Always [`FORMAT`].
    pub format: String,
    /// The format's version.
    pub version: u32,
    /// The account's address it was exported from (shown on Import, not checked).
    pub address: String,
    /// When it was made (Unix seconds).
    pub exported_at: i64,
    /// The records.
    pub records: Vec<Entry>,
}

/// An export read back: the records of known kinds with their inner ids.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    /// The address it was exported from.
    pub address: String,
    /// When it was made (Unix seconds).
    pub exported_at: i64,
    /// `(kind, inner id, record)` of every record of a known kind.
    pub records: Vec<(String, String, Value)>,
    /// How many records of kinds this build does not know were left out.
    pub skipped: usize,
}

/// The inner id of `record` of `kind`, or `None` if the kind is unknown or the record
/// lacks it (a non-empty `id` for an annotation, a letter or a star, `library` for a pin or an
/// access, `account` for a contact, `key` for a group conversation, `content_key`
/// otherwise).
///
/// # Examples
///
/// ```
/// use serde_json::json;
/// use shelfgauge_core::personal_export::inner_id;
///
/// assert_eq!(inner_id("position", &json!({"content_key": "AAEC"})).as_deref(), Some("AAEC"));
/// assert_eq!(inner_id("annotation", &json!({"id": "n1"})).as_deref(), Some("n1"));
/// assert_eq!(inner_id("pin", &json!({"library": "00ff"})).as_deref(), Some("00ff"));
/// assert_eq!(inner_id("letter", &json!({"id": "in:00ff:l1"})).as_deref(), Some("in:00ff:l1"));
/// assert_eq!(inner_id("star", &json!({"id": "in:00ff:l1"})).as_deref(), Some("in:00ff:l1"));
/// assert_eq!(inner_id("group", &json!({"key": "00ff"})).as_deref(), Some("00ff"));
/// assert_eq!(inner_id("film", &json!({"id": "n1"})), None);
/// ```
pub fn inner_id(kind: &str, record: &Value) -> Option<String> {
    let field = match kind {
        "annotation" | "letter" | "star" => "id",
        "pin" | "access" => "library",
        "contact" => "account",
        "group" => "key",
        "position" | "shelf_item" => "content_key",
        _ => return None,
    };
    record
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .map(str::to_owned)
}

/// The file of `address`'s `records` (`(kind, record)`), made at `exported_at`.
pub fn write(address: &str, exported_at: i64, records: Vec<(String, Value)>) -> String {
    let export = Export {
        format: FORMAT.to_owned(),
        version: VERSION,
        address: address.to_owned(),
        exported_at,
        records: records
            .into_iter()
            .map(|(kind, record)| Entry { kind, record })
            .collect(),
    };
    serde_json::to_string_pretty(&export).expect("an export serializes")
}

/// Reads an export file.
///
/// # Examples
///
/// ```
/// use serde_json::json;
/// use shelfgauge_core::personal_export::{parse, write};
///
/// let file = write("olga.smiths@hub.example", 1, vec![
///     ("position".into(), json!({"content_key": "AAEC", "updated_at": 5})),
///     ("film".into(), json!({"id": "x"})),
/// ]);
/// let parsed = parse(&file).unwrap();
/// assert_eq!(parsed.records[0].1, "AAEC");
/// assert_eq!(parsed.skipped, 1);
/// ```
pub fn parse(text: &str) -> Result<Parsed, ExportError> {
    if text.len() > MAX_LEN {
        return Err(ExportError::TooLarge);
    }
    let value: Value = serde_json::from_str(text).map_err(|_| ExportError::NotAnExport)?;
    if value.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err(ExportError::NotAnExport);
    }
    let version = value
        .get("version")
        .and_then(Value::as_u64)
        .ok_or(ExportError::NotAnExport)?;
    if version > u64::from(VERSION) {
        return Err(ExportError::NewerVersion(
            u32::try_from(version).unwrap_or(u32::MAX),
        ));
    }
    let export: Export = serde_json::from_value(value).map_err(|_| ExportError::NotAnExport)?;
    let mut parsed = Parsed {
        address: export.address,
        exported_at: export.exported_at,
        records: Vec::with_capacity(export.records.len()),
        skipped: 0,
    };
    for entry in export.records {
        if !KINDS.contains(&entry.kind.as_str()) {
            parsed.skipped += 1;
            continue;
        }
        let id = inner_id(&entry.kind, &entry.record);
        let timed = entry.record.get("updated_at").is_some_and(Value::is_i64);
        let (Some(id), true) = (id, timed && entry.record.is_object()) else {
            return Err(ExportError::BadRecord(entry.kind));
        };
        parsed.records.push((entry.kind, id, entry.record));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn note() -> Value {
        json!({"id": "0f8f", "content_key": "AAEC", "note": "a note", "updated_at": 3})
    }

    #[test]
    fn an_export_reads_back() {
        let file = write(
            "olga.smiths@hub.example",
            1_800_000_000,
            vec![
                ("annotation".into(), note()),
                (
                    "shelf_item".into(),
                    json!({"content_key": "AAEC", "updated_at": 1}),
                ),
            ],
        );
        let parsed = parse(&file).unwrap();
        assert_eq!(parsed.address, "olga.smiths@hub.example");
        assert_eq!(parsed.exported_at, 1_800_000_000);
        assert_eq!(
            parsed.records,
            vec![
                ("annotation".into(), "0f8f".into(), note()),
                (
                    "shelf_item".into(),
                    "AAEC".into(),
                    json!({"content_key": "AAEC", "updated_at": 1})
                ),
            ]
        );
        assert_eq!(parsed.skipped, 0);
    }

    #[test]
    fn other_files_and_newer_versions_are_refused() {
        assert_eq!(parse("not json"), Err(ExportError::NotAnExport));
        assert_eq!(
            parse(r#"{"format":"something","version":1}"#),
            Err(ExportError::NotAnExport)
        );
        assert_eq!(
            parse(r#"{"format":"shelfgauge-personal-export","version":2,"records":[]}"#),
            Err(ExportError::NewerVersion(2))
        );
        assert_eq!(
            parse(r#"{"format":"shelfgauge-personal-export","version":1}"#),
            Err(ExportError::NotAnExport)
        );
    }

    #[test]
    fn a_record_without_its_place_or_time_is_refused() {
        for (kind, record) in [
            (
                "annotation",
                json!({"content_key": "AAEC", "updated_at": 1}),
            ),
            ("position", json!({"content_key": "", "updated_at": 1})),
            ("position", json!({"content_key": "AAEC"})),
            (
                "position",
                json!({"content_key": "AAEC", "updated_at": "1"}),
            ),
        ] {
            let file = write("a.b", 0, vec![(kind.into(), record)]);
            assert_eq!(parse(&file), Err(ExportError::BadRecord(kind.into())));
        }
    }
}
