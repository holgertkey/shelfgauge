//! WebAssembly bindings of `shelfgauge-core` for the hub's reader app.
//!
//! The reader app decrypts and inflates a publication's blobs in JavaScript (WebCrypto,
//! `DecompressionStream`) and hands the plaintext here: this crate decodes the
//! manifest and the parts and renders them with the same code as the instance, so
//! untrusted data becomes escaped HTML. It also derives the keys of a hub password
//! (Argon2id has no WebCrypto counterpart) and checks account addresses with the
//! hub's rules, and it keeps, searches and lists a library's catalog
//! ([`LibraryCatalog`]); it seals to public keys, seals and opens letters and signs
//! ([`crypto`]). The boundary carries only bytes, strings and JSON strings.
//!
//! Built with `scripts/build-wasm.sh` into `assets/hub/pkg/` (committed); natively it
//! builds as a plain library for the tests.

#![warn(missing_docs)]

pub mod access;
pub mod book;
pub mod card;
pub mod catalog;
pub mod crypto;
pub mod mail;

use shelfgauge_core::annotations::anchor::Anchor;
use shelfgauge_core::format::model::BlockId;
use shelfgauge_core::publication::container;
use shelfgauge_core::{address, password, personal_export, recovery};
use wasm_bindgen::prelude::*;

/// An opened publication (see [`book::Book`]).
#[wasm_bindgen]
pub struct Reader(book::Book);

#[wasm_bindgen]
impl Reader {
    /// Opens a publication from its decoded manifest bytes.
    #[wasm_bindgen(constructor)]
    pub fn new(manifest: &[u8]) -> Result<Reader, JsError> {
        book::Book::open(manifest).map(Reader).map_err(error)
    }

    /// The manifest's figures, as JSON.
    pub fn summary(&self) -> String {
        self.0.summary()
    }

    /// The number of parts.
    #[wasm_bindgen(js_name = partCount)]
    pub fn part_count(&self) -> usize {
        self.0.part_count()
    }

    /// Adds the decoded blob of part `index` (0-based).
    #[wasm_bindgen(js_name = addPart)]
    pub fn add_part(&mut self, index: usize, bytes: &[u8]) -> Result<(), JsError> {
        self.0.add_part(index, bytes).map_err(error)
    }

    /// The HTML of part `index`.
    #[wasm_bindgen(js_name = renderPart)]
    pub fn render_part(&self, index: usize) -> Result<String, JsError> {
        self.0.render_part(index).map_err(error)
    }

    /// The table of contents with part `current` marked.
    #[wasm_bindgen(js_name = renderToc)]
    pub fn render_toc(&self, current: usize) -> String {
        self.0.render_toc(current)
    }

    /// Whether every part has been added.
    pub fn complete(&self) -> bool {
        self.0.complete()
    }

    /// Builds the book's text from all parts (quotes, positions, lists, search).
    #[wasm_bindgen(js_name = loadText)]
    pub fn load_text(&mut self) -> Result<(), JsError> {
        self.0.load_text().map_err(error)
    }

    /// The 0-based part of block `block` (`"b12"`).
    #[wasm_bindgen(js_name = partOf)]
    pub fn part_of(&self, block: &str) -> Option<u32> {
        self.0
            .part_of(block_id(block).ok()?)
            .and_then(|part| u32::try_from(part).ok())
    }

    /// The quote of a selection `{start_block, start_offset, end_block, end_offset}`
    /// (blocks as `"b12"`), as JSON `{text, prefix, suffix, section_title}`.
    pub fn quote(&self, anchor: &str) -> Result<String, JsError> {
        #[derive(serde::Deserialize)]
        struct Selection {
            start_block: String,
            start_offset: u32,
            end_block: String,
            end_offset: u32,
        }
        let s: Selection =
            serde_json::from_str(anchor).map_err(|e| JsError::new(&e.to_string()))?;
        let anchor = Anchor {
            start_block: block_id(&s.start_block)?,
            start_offset: s.start_offset,
            end_block: block_id(&s.end_block)?,
            end_offset: s.end_offset,
        };
        json(&self.0.quote(&anchor).map_err(book_error)?)
    }

    /// The quote of a bookmark at code point `offset` of `block` (0, or left out: the
    /// block's start), as JSON (see [`Reader::quote`]).
    pub fn bookmark(&self, block: &str, offset: Option<u32>) -> Result<String, JsError> {
        json(
            &self
                .0
                .bookmark(block_id(block)?, offset.unwrap_or(0))
                .map_err(book_error)?,
        )
    }

    /// A reading position at `block` as JSON `{suffix, progress}`; `null` in the notes.
    pub fn position(&self, block: &str) -> Result<String, JsError> {
        json(&self.0.position(block_id(block)?).map_err(book_error)?)
    }

    /// The block (`"b12"`) to open a saved position (block ordinal, fingerprint) at.
    pub fn resume(&self, block: u32, suffix: &str) -> Option<String> {
        self.0
            .resume(BlockId::new(block)?, suffix)
            .map(|b| b.to_string())
    }

    /// The sidebar's lists for a JSON array of the book's live annotation records.
    pub fn lists(&self, annotations: &str) -> Result<String, JsError> {
        let records: Vec<book::AnnotationRecord> =
            serde_json::from_str(annotations).map_err(|e| JsError::new(&e.to_string()))?;
        self.0.lists(&records).map_err(book_error)
    }

    /// The Search tab's results for `query`; `current` is the followed result.
    pub fn find(&self, query: &str, current: Option<u32>) -> Result<String, JsError> {
        self.0
            .find(query, current.map(|c| c as usize))
            .map_err(book_error)
    }
}

/// A library's catalog on the device (see [`catalog::DeviceCatalog`]): the page
/// decrypts and inflates the blobs and hands the plaintexts here.
#[wasm_bindgen]
#[derive(Default)]
pub struct LibraryCatalog(catalog::DeviceCatalog);

#[wasm_bindgen]
impl LibraryCatalog {
    /// An empty catalog.
    #[wasm_bindgen(constructor)]
    pub fn new() -> LibraryCatalog {
        Self::default()
    }

    /// Takes the plaintext of a new index; throws if its generation is below `lowest`
    /// (the highest seen). JSON `{generation, entries, chunks: [sha256 hex], window:
    /// {hours, always} | null}` (hours of the week in UTC, 0: Monday 00:00).
    #[wasm_bindgen(js_name = setIndex)]
    pub fn set_index(&mut self, plain: &[u8], lowest: f64) -> Result<String, JsError> {
        self.0
            .set_index(plain, lowest as u64)
            .map_err(catalog_error)
    }

    /// Adds the plaintext of chunk `number`; throws if it does not match the index.
    #[wasm_bindgen(js_name = setChunk)]
    pub fn set_chunk(&mut self, number: u32, plain: &[u8]) -> Result<(), JsError> {
        self.0.set_chunk(number, plain).map_err(catalog_error)
    }

    /// Adds chunk `number` kept on this device with its hash (hex), checked against
    /// the index by that hash only (it was checked by its bytes when it was fetched).
    #[wasm_bindgen(js_name = setKeptChunk)]
    pub fn set_kept_chunk(&mut self, number: u32, plain: &[u8], hash: &str) -> Result<(), JsError> {
        self.0
            .set_kept_chunk(number, plain, hash)
            .map_err(catalog_error)
    }

    /// Drops the index and every chunk.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The number of books.
    pub fn size(&self) -> usize {
        self.0.len()
    }

    /// The book with id `id` (hex) as JSON, or `undefined`.
    pub fn get(&self, id: &str) -> Option<String> {
        self.0.get(id)
    }

    /// A page of `search`, `all`, `recent`, `author`, `series` or `genre` (with the
    /// query, key or code in `arg`), as JSON `{total, entries}`.
    pub fn list(
        &self,
        list: &str,
        arg: &str,
        offset: usize,
        limit: usize,
    ) -> Result<String, JsError> {
        self.0.list(list, arg, offset, limit).map_err(catalog_error)
    }

    /// The `authors`, `series` or `genres` with their counts, as JSON.
    pub fn names(&self, which: &str) -> Result<String, JsError> {
        self.0.names(which).map_err(catalog_error)
    }
}

/// Checks the start of a book file (its first `HEAD_LEN` bytes, see
/// [`container::check_head`]); throws for any other file, an EPUB too.
#[wasm_bindgen(js_name = bookFileHead)]
pub fn book_file_head(head: &[u8]) -> Result<(), JsError> {
    container::check_head(head).map_err(container_error)
}

/// The number of bytes at the start of a book file that [`book_file_head`] checks.
#[wasm_bindgen(js_name = bookFileHeadLength)]
pub fn book_file_head_length() -> usize {
    container::HEAD_LEN
}

/// Where the central directory of a book file of `file_len` bytes is, from its last
/// 22 bytes: JSON `{offset, size}`.
#[wasm_bindgen(js_name = bookFileDirectory)]
pub fn book_file_directory(tail: &[u8], file_len: f64) -> Result<String, JsError> {
    let dir = container::end_of_directory(tail, file_len as u64).map_err(container_error)?;
    Ok(format!(
        r#"{{"offset":{},"size":{}}}"#,
        dir.offset, dir.size
    ))
}

/// The entries of a book file from its last 22 bytes and its central directory: JSON
/// `[{name, offset, size}]` in file order (`mimetype`, `sg.json`, then the blobs at
/// their hub paths); the data of each is the file's bytes `offset..offset + size`.
#[wasm_bindgen(js_name = bookFileEntries)]
pub fn book_file_entries(tail: &[u8], directory: &[u8], file_len: f64) -> Result<String, JsError> {
    let dir = container::end_of_directory(tail, file_len as u64).map_err(container_error)?;
    let entries = container::entries(directory, &dir).map_err(container_error)?;
    let list: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| serde_json::json!({ "name": e.name.to_string(), "offset": e.offset, "size": e.size }))
        .collect();
    json(&list)
}

/// The login key and the wrapping key of a hub password (see
/// [`shelfgauge_core::password::derive`]): 64 bytes, the login key first. Throws for
/// parameters below the built-in minimum, so a hub cannot weaken them.
#[wasm_bindgen(js_name = deriveKeys)]
pub fn derive_keys(
    password: &str,
    salt: &[u8],
    memory_kib: u32,
    iterations: u32,
) -> Result<Vec<u8>, JsError> {
    let keys = password::derive(password, salt, memory_kib, iterations)
        .map_err(|e| JsError::new(&e.to_string()))?;
    Ok([keys.login_key, keys.wrapping_key].concat())
}

/// The built-in password rules as JSON `{memory_kib, iterations, salt_len,
/// min_chars}`: the weakest parameters [`derive_keys`] accepts, the salt length and
/// the shortest new password.
#[wasm_bindgen(js_name = passwordRules)]
pub fn password_rules() -> String {
    serde_json::json!({
        "memory_kib": password::MIN_MEMORY_KIB,
        "iterations": password::MIN_ITERATIONS,
        "salt_len": password::SALT_LEN,
        "min_chars": password::MIN_PASSWORD_CHARS,
    })
    .to_string()
}

/// A name's key for sorting and merging, as the library makes it
/// ([`shelfgauge_core::fold::normalize_key`]): what the catalog's lists of authors and
/// series take.
#[wasm_bindgen(js_name = normalizeKey)]
pub fn normalize_key(text: &str) -> String {
    shelfgauge_core::fold::normalize_key(text)
}

/// A name or handle in its stored form, or `undefined` if it breaks the hub's format
/// (see [`shelfgauge_core::address::normalize_label`]).
#[wasm_bindgen(js_name = normalizeLabel)]
pub fn normalize_label(text: &str) -> Option<String> {
    address::normalize_label(text)
}

/// A name or handle typed into a field of its own, in its stored form (one leading `@`
/// allowed), or `undefined` if it breaks the hub's format (see
/// [`shelfgauge_core::address::read_label`]).
#[wasm_bindgen(js_name = readLabel)]
pub fn read_label(text: &str) -> Option<String> {
    address::read_label(text)
}

/// The QR code of `text` as inline SVG with `label` as its accessible name, or
/// `undefined` if the text is too long (the reader's Add a device: made here, so the
/// link's fragment never reaches the hub).
#[wasm_bindgen(js_name = qrSvg)]
pub fn qr_svg(text: &str, label: &str) -> Option<String> {
    shelfgauge_core::qr::svg(text, label)
}

/// The address to sign in with on the hub `hub` (the page's own, `location.host`):
/// `name.handle` for `name.handle` or `name.handle@<hub>`, or `undefined` if the text
/// is not a person's address on this hub.
#[wasm_bindgen(js_name = normalizeSignIn)]
pub fn normalize_sign_in(text: &str, hub: &str) -> Option<String> {
    let hub = address::normalize_hub(hub)?;
    let here = address::Here { hub: &hub };
    match address::parse(text, here).ok()? {
        address::Address::Person {
            name,
            handle,
            hub: at,
        } if at == hub => Some(address::account_key(&name, &handle)),
        _ => None,
    }
}

/// Reads an address from the hub `hub`; a single label is a library, a person is
/// `name.library`. Answers JSON `{ "kind": "library" | "person" | "pattern", "name"?,
/// "handle", "hub", "full" }`, or throws the reason in English.
#[wasm_bindgen(js_name = parseAddress)]
pub fn parse_address(text: &str, hub: &str) -> Result<String, JsError> {
    let hub = address::normalize_hub(hub).ok_or_else(|| JsError::new("invalid hub"))?;
    let here = address::Here { hub: &hub };
    let parsed = address::parse(text, here).map_err(|e| JsError::new(&e.to_string()))?;
    let full = parsed.to_string();
    let value = match &parsed {
        address::Address::Library { handle, hub } => {
            serde_json::json!({ "kind": "library", "handle": handle, "hub": hub, "full": full })
        }
        address::Address::Person { name, handle, hub } => serde_json::json!({
            "kind": "person", "name": name, "handle": handle, "hub": hub, "full": full,
        }),
        address::Address::Pattern { handle, hub } => {
            serde_json::json!({ "kind": "pattern", "handle": handle, "hub": hub, "full": full })
        }
    };
    Ok(value.to_string())
}

/// The shortest unambiguous form of the full address `full` from the hub `hub`, or
/// `undefined` if `full` is not a full address.
#[wasm_bindgen(js_name = displayAddress)]
pub fn display_address(full: &str, hub: &str) -> Option<String> {
    let hub = address::normalize_hub(hub)?;
    if !full.contains('@') {
        return None;
    }
    let here = address::Here { hub: &hub };
    let parsed = address::parse(full, here).ok()?;
    Some(parsed.display_from(here))
}

/// A new recovery code made from 17 fresh random bytes (`crypto.getRandomValues`), as
/// it is shown: groups of four joined by dashes (see
/// [`shelfgauge_core::recovery::RecoveryCode`]). Throws for another length.
#[wasm_bindgen(js_name = recoveryCode)]
pub fn recovery_code(random: &[u8]) -> Result<String, JsError> {
    let random: [u8; recovery::CODE_RANDOM_LEN] = random
        .try_into()
        .map_err(|_| JsError::new("a recovery code needs 17 random bytes"))?;
    Ok(recovery::RecoveryCode::from_random(random).grouped())
}

/// The recovery code a person typed in its grouped form, or `undefined` if it is not
/// one (case, spaces and dashes do not matter; `O` is `0`, `I` and `L` are `1`).
#[wasm_bindgen(js_name = parseRecoveryCode)]
pub fn parse_recovery_code(text: &str) -> Option<String> {
    recovery::RecoveryCode::parse(text)
        .ok()
        .map(|c| c.grouped())
}

/// The recovery login and wrapping key of a code (64 bytes, the login first). Throws
/// if the text is not a code.
#[wasm_bindgen(js_name = recoveryKeys)]
pub fn recovery_keys(code: &str) -> Result<Vec<u8>, JsError> {
    let keys = recovery::RecoveryCode::parse(code)
        .map_err(|e| JsError::new(&e.to_string()))?
        .keys();
    Ok([keys.login_key, keys.wrapping_key].concat())
}

/// An export of personal data (see [`shelfgauge_core::personal_export`]) of
/// `address`, made at `exported_at`, of `records`: a JSON array
/// `[{ "kind", "record" }]` of the record plaintexts. Throws for other JSON.
#[wasm_bindgen(js_name = writeExport)]
pub fn write_export(address: &str, exported_at: f64, records: &str) -> Result<String, JsError> {
    let entries: Vec<personal_export::Entry> =
        serde_json::from_str(records).map_err(|e| JsError::new(&e.to_string()))?;
    Ok(personal_export::write(
        address,
        exported_at as i64,
        entries.into_iter().map(|e| (e.kind, e.record)).collect(),
    ))
}

/// Reads an export file: JSON `{ "address", "exported_at", "skipped", "records": [{
/// "kind", "id", "record" }] }` (the records of known kinds, with their inner ids).
/// Throws a message for the person if it is not an export this reader reads.
#[wasm_bindgen(js_name = readExport)]
pub fn read_export(text: &str) -> Result<String, JsError> {
    let parsed = personal_export::parse(text).map_err(|e| JsError::new(&e.to_string()))?;
    let records: Vec<serde_json::Value> = parsed
        .records
        .into_iter()
        .map(|(kind, id, record)| serde_json::json!({"kind": kind, "id": id, "record": record}))
        .collect();
    json(&serde_json::json!({
        "address": parsed.address,
        "exported_at": parsed.exported_at,
        "skipped": parsed.skipped,
        "records": records,
    }))
}

fn catalog_error(e: catalog::CatalogError) -> JsError {
    JsError::new(&e.0)
}

fn container_error(e: container::ContainerError) -> JsError {
    JsError::new(&e.to_string())
}

fn error(e: shelfgauge_core::publication::FormatError) -> JsError {
    JsError::new(&e.to_string())
}

fn book_error(e: book::BookError) -> JsError {
    JsError::new(&e.0)
}

fn block_id(text: &str) -> Result<BlockId, JsError> {
    text.parse()
        .map_err(|_| JsError::new(&format!("not a block id: {text}")))
}

fn json(value: &impl serde::Serialize) -> Result<String, JsError> {
    serde_json::to_string(value).map_err(|e| JsError::new(&e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::normalize_sign_in;

    #[test]
    fn sign_in_takes_a_person_and_never_a_single_label() {
        // A single label is a library (V3 Phase 53.1 decision 10), never a person of
        // one's own library, so sign-in refuses it.
        let hub = "hub.shelfgauge.org";
        for text in ["olga", "@olga", "olga@hub.shelfgauge.org", "olga@smiths"] {
            assert_eq!(normalize_sign_in(text, hub), None, "{text}");
        }
        for text in [
            " Olga.Smiths ",
            "@olga.smiths",
            "olga.smiths@hub.shelfgauge.org",
        ] {
            assert_eq!(
                normalize_sign_in(text, hub).as_deref(),
                Some("olga.smiths"),
                "{text}"
            );
        }
        assert_eq!(normalize_sign_in("olga.smiths@other.example", hub), None);
    }
}
