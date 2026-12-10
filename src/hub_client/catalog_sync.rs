//! The library's catalog on its hub (Phase 31): the books of the Showcase
//! ([`super::showcase`]) as the sealed blobs of `shelfgauge_core::catalog`, built from
//! the index and uploaded by the library's token.
//!
//! [`build`] turns the Showcase into entries (readable books only, one per content,
//! the lowest book id of duplicates); [`sync_catalog`] uploads what changed: the
//! chunks whose plaintext changed (each chunk's hash stored once its upload
//! succeeded, so an interrupted run resumes), then the index under a new generation,
//! then deletes the blobs the index no longer names (worked out from the hub's
//! listing, so crashes and key changes are cleaned up too). A new library key
//! generation makes a new catalog key and uploads everything again. An empty Showcase
//! still has an index (no entries, one empty chunk), so a member's reader tells
//! "nothing on the Showcase" from "never uploaded".
//!
//! The generation is `max(last + 1, now in milliseconds)`: it grows even if this state
//! is lost, since the members' readers refuse a lower one (an upload takes far longer
//! than a millisecond, so the counter never runs ahead of the clock). Never logged: the catalog key, titles,
//! book and cover ids.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::catalog::{CatalogKey, audience_catalog_header, catalog_header, seal};
use super::keys::AccountKey;
use super::showcase;
use super::store::{self, HubLibrary};
use super::sync::SyncError;
use super::{ClientError, HubClient, ROUND_INFO_AGE};
use crate::publication::format::PublicationId;
use crate::storage::StorageError;
use crate::storage::books::catalog_rows;
use shelfgauge_core::catalog::{
    BookId, CATALOG_FORMAT_VERSION, CatalogPath, Chunk, ContactWindow, CoverId, Entry, Index,
    Scope, ScopedPath, SeriesRef, chunk_count, chunk_of, cover_id, cut_description, format_code,
};

/// The catalog as built from the Showcase.
#[derive(Debug, Clone, Default)]
pub struct Built {
    /// The entries, by book id.
    pub entries: Vec<Entry>,
    /// The library's book (its lowest id) of each entry.
    pub books: HashMap<BookId, i64>,
    /// The book of each thumbnail id.
    pub covers: HashMap<CoverId, i64>,
}

/// The publications this library made that are on the hub, by content key (of any
/// profile: every member's device opens them).
pub fn own_publications(
    conn: &Connection,
) -> Result<HashMap<Vec<u8>, PublicationId>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT book_key, publication_id FROM hub_shelf
          WHERE own = 1 AND kind = 'upload' AND state = 'published'
                AND publication_id IS NOT NULL
          ORDER BY profile_id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (key, id) = row?;
        if let Ok(id) = <[u8; 16]>::try_from(id) {
            out.entry(key).or_insert(PublicationId::new(id));
        }
    }
    Ok(out)
}

/// The catalog of the books on the Showcase now (`marks`, the folders open), with the
/// publications already on the hub; thumbnail ids under `key`.
pub fn build(
    index: &Connection,
    marks: &[crate::storage::folders::FolderPath],
    published: &HashMap<Vec<u8>, PublicationId>,
    key: &CatalogKey,
) -> Result<Built, StorageError> {
    let ids: Vec<i64> = showcase::showcase_books(index, marks)?
        .into_iter()
        .map(|b| b.id)
        .collect();
    let mut built = Built::default();
    // By book id: of duplicates the lowest id stays.
    for row in catalog_rows(index, &ids)? {
        let Some(content_key) = row.content_key else {
            continue;
        };
        let id = BookId::from_content_key(&content_key);
        if built.books.contains_key(&id) {
            continue;
        }
        built.books.insert(id, row.id);
        let cover = row.has_cover.then(|| cover_id(key.as_bytes(), &id));
        if let Some(cover) = cover {
            built.covers.insert(cover, row.id);
        }
        built.entries.push(Entry {
            id,
            sort_as: row.sort_title,
            author: row.authors,
            series: row
                .series
                .into_iter()
                .map(|s| SeriesRef {
                    name: s.name,
                    position: s.number,
                })
                .collect(),
            subject: row.genres,
            language: row.language,
            published: None,
            format: format_code(&row.format),
            size: row.size,
            description: cut_description(&row.annotation),
            added: row.added_at.max(0) as u64,
            publication: published.get(&content_key).map(|p| *p.as_bytes()),
            cover,
            title: row.title,
        });
    }
    built.entries.sort_by_key(|a| a.id);
    Ok(built)
}

/// The tables a catalog's state lives in on this library, by its scope: the members'
/// catalog in `hub_catalog*` (userdata v8), the audience's in `hub_audience_catalog*`
/// (v21, V3 Phase 51).
struct Tables {
    catalog: &'static str,
    chunks: &'static str,
    covers: &'static str,
}

fn tables(scope: Scope) -> Tables {
    match scope {
        Scope::Members => Tables {
            catalog: "hub_catalog",
            chunks: "hub_catalog_chunks",
            covers: "hub_catalog_covers",
        },
        Scope::Audience => Tables {
            catalog: "hub_audience_catalog",
            chunks: "hub_audience_chunks",
            covers: "hub_audience_covers",
        },
    }
}

/// The catalog's state on this library.
#[derive(Debug, Clone)]
struct State {
    key: CatalogKey,
    key_id: u32,
    generation: u64,
    chunk_count: u32,
    index_hash: Option<Vec<u8>>,
}

fn load(conn: &Connection, scope: Scope) -> Result<Option<State>, StorageError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT catalog_key, key_id, generation, chunk_count, index_hash FROM {}
                  WHERE id = 1",
                tables(scope).catalog
            ),
            [],
            |row| {
                let key: Vec<u8> = row.get(0)?;
                Ok((
                    key,
                    row.get::<_, u32>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, u32>(3)?,
                    row.get::<_, Option<Vec<u8>>>(4)?,
                ))
            },
        )
        .optional()?
        .and_then(|(key, key_id, generation, chunk_count, index_hash)| {
            Some(State {
                key: CatalogKey::new(key.try_into().ok()?),
                key_id,
                generation: generation.max(0) as u64,
                chunk_count,
                index_hash,
            })
        }))
}

/// Starts over with a new catalog key sealed under key generation `key_id` (the
/// library key's, or the audience key's): every chunk and thumbnail is uploaded again;
/// the generation is kept.
fn reset(
    conn: &Connection,
    scope: Scope,
    key: &CatalogKey,
    key_id: u32,
) -> Result<(), StorageError> {
    let t = tables(scope);
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        &format!(
            "INSERT INTO {} (id, catalog_key, key_id) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET catalog_key = excluded.catalog_key,
               key_id = excluded.key_id, chunk_count = 0, index_hash = NULL",
            t.catalog
        ),
        params![key.as_bytes().as_slice(), key_id],
    )?;
    tx.execute_batch(&format!(
        "DELETE FROM {}; DELETE FROM {};",
        t.chunks, t.covers
    ))?;
    tx.commit()?;
    Ok(())
}

/// Forgets the state of the catalog `scope` (its blobs on the hub were deleted): a
/// new one starts with a new catalog key. Its generation still grows, from the clock.
fn forget(conn: &Connection, scope: Scope) -> Result<(), StorageError> {
    let t = tables(scope);
    conn.execute_batch(&format!(
        "DELETE FROM {}; DELETE FROM {}; DELETE FROM {};",
        t.catalog, t.chunks, t.covers
    ))?;
    Ok(())
}

fn chunk_hashes(conn: &Connection, scope: Scope) -> Result<HashMap<u32, Vec<u8>>, StorageError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT number, sha256 FROM {}",
        tables(scope).chunks
    ))?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The current catalog key, once a catalog was built.
pub fn catalog_key(conn: &Connection) -> Result<Option<CatalogKey>, StorageError> {
    catalog_key_in(conn, Scope::Members)
}

/// The current catalog key of the catalog `scope`, once it was built.
pub fn catalog_key_in(conn: &Connection, scope: Scope) -> Result<Option<CatalogKey>, StorageError> {
    Ok(load(conn, scope)?.map(|state| state.key))
}

/// Notes that thumbnail `id` (sealed, `size` bytes) is on the hub.
pub fn cover_uploaded(
    conn: &Connection,
    id: &CoverId,
    size: u64,
    now: i64,
) -> Result<(), StorageError> {
    cover_uploaded_in(conn, Scope::Members, id, size, now)
}

/// Notes that thumbnail `id` of the catalog `scope` (sealed, `size` bytes) is on the
/// hub.
pub fn cover_uploaded_in(
    conn: &Connection,
    scope: Scope,
    id: &CoverId,
    size: u64,
    now: i64,
) -> Result<(), StorageError> {
    conn.execute(
        &format!(
            "INSERT INTO {} (cover_id, uploaded_at, size) VALUES (?1, ?2, ?3)
             ON CONFLICT (cover_id) DO UPDATE SET size = excluded.size",
            tables(scope).covers
        ),
        params![id.as_bytes().as_slice(), now, size as i64],
    )?;
    Ok(())
}

/// The size counted for a thumbnail uploaded before its size was noted (about what a
/// sealed thumbnail takes, rounded up).
pub const THUMBNAIL_SIZE_GUESS: u64 = 8 * 1024;

/// How many thumbnails are on the hub, as far as this library knows, and their sealed
/// bytes (those of unknown size counted as [`THUMBNAIL_SIZE_GUESS`]): both catalogs'
/// (V3 Phase 51), since the thumbnails made ahead share one budget.
pub fn uploaded_cover_usage(conn: &Connection) -> Result<(u64, u64), StorageError> {
    let (count, bytes): (i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(coalesce(size, ?1)), 0) FROM (
           SELECT size FROM hub_catalog_covers UNION ALL SELECT size FROM hub_audience_covers)",
        [THUMBNAIL_SIZE_GUESS as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((count.max(0) as u64, bytes.max(0) as u64))
}

/// The thumbnails on the hub, as far as this library knows.
pub fn uploaded_covers(conn: &Connection) -> Result<HashSet<CoverId>, StorageError> {
    uploaded_covers_in(conn, Scope::Members)
}

/// The thumbnails of the catalog `scope` on the hub, as far as this library knows.
pub fn uploaded_covers_in(
    conn: &Connection,
    scope: Scope,
) -> Result<HashSet<CoverId>, StorageError> {
    let mut stmt = conn.prepare(&format!("SELECT cover_id FROM {}", tables(scope).covers))?;
    let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
    let mut out = HashSet::new();
    for row in rows {
        if let Ok(id) = <[u8; 16]>::try_from(row?) {
            out.insert(CoverId::new(id));
        }
    }
    Ok(out)
}

/// What [`sync_catalog`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The hub keeps no catalogs (older than 0.22, or another catalog format).
    Unsupported,
    /// The library has no key yet (nothing to seal under).
    NoKey,
    /// Nothing changed.
    Unchanged,
    /// Uploaded: the number of chunks sent and the index's generation.
    Uploaded {
        /// Chunks uploaded.
        chunks: usize,
        /// The new generation.
        generation: u64,
    },
}

/// The time in milliseconds since the Unix epoch.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// What an index lists: key generation, entry count, chunk hashes, the contact
/// window.
fn index_identity(
    key_id: u32,
    entries: usize,
    hashes: &[[u8; 32]],
    window: Option<&ContactWindow>,
) -> Vec<u8> {
    let mut hash = Sha256::new();
    hash.update(key_id.to_be_bytes());
    hash.update((entries as u64).to_be_bytes());
    for h in hashes {
        hash.update(h);
    }
    match window {
        Some(window) => {
            hash.update([1, u8::from(window.always)]);
            hash.update(window.hours);
        }
        None => hash.update([0]),
    }
    hash.finalize().to_vec()
}

/// Builds the catalog from the Showcase and uploads what changed (see the module
/// documentation), with the contact window `window` in its index
/// ([`presence::window`](super::presence::window)); `index` is a connection to the
/// library's index. Runs blocking HTTP; the user-data lock is not held during hub
/// calls.
pub fn sync_catalog(
    userdata: &crate::annotations::store::UserData,
    index: &Connection,
    library: &HubLibrary,
    client: &HubClient,
    window: Option<ContactWindow>,
) -> Result<Outcome, SyncError> {
    let info = client.info_recent(ROUND_INFO_AGE)?;
    if !info
        .catalog_formats
        .is_some_and(|range| range.contains(CATALOG_FORMAT_VERSION))
    {
        return Ok(Outcome::Unsupported);
    }
    let (library_key_id, library_key, state, marks, published) = {
        let conn = userdata.lock();
        let Some((key_id, key)) = store::current_library_key(&conn)? else {
            return Ok(Outcome::NoKey);
        };
        let state = state_for(&conn, Scope::Members, key_id)?;
        (
            key_id,
            key,
            state,
            showcase::marks(&conn)?,
            own_publications(&conn)?,
        )
    };
    let built = build(index, &marks, &published, &state.key)?;
    let header = || {
        catalog_header(
            &library.library_id,
            library_key_id,
            &library_key,
            &state.key,
        )
    };
    let outcome = upload(
        userdata,
        library,
        client,
        Scope::Members,
        &state,
        &built,
        window,
        header,
    )?;
    if let Outcome::Uploaded { chunks, .. } = outcome {
        tracing::info!(
            books = built.entries.len(),
            chunks,
            "catalog uploaded to the hub"
        );
    }
    Ok(outcome)
}

/// The state of the catalog `scope`, started over with a new catalog key when it was
/// sealed under another generation than `key_id` (or never built).
fn state_for(conn: &Connection, scope: Scope, key_id: u32) -> Result<State, SyncError> {
    let state = load(conn, scope)?;
    if let Some(state) = state.filter(|s| s.key_id == key_id) {
        return Ok(state);
    }
    let fresh = CatalogKey::generate().map_err(ClientError::from)?;
    reset(conn, scope, &fresh, key_id)?;
    Ok(load(conn, scope)?.expect("written above"))
}

/// Uploads the catalog `scope` built as `built` from its `state`: the changed chunks,
/// the index (with `header`, made only when the index goes up) and the clean-up of
/// what the index no longer names. The user-data lock is not held during hub calls.
#[allow(clippy::too_many_arguments)]
fn upload(
    userdata: &crate::annotations::store::UserData,
    library: &HubLibrary,
    client: &HubClient,
    scope: Scope,
    state: &State,
    built: &Built,
    window: Option<ContactWindow>,
    header: impl FnOnce() -> Result<Vec<u8>, getrandom::Error>,
) -> Result<Outcome, SyncError> {
    let place = |path: CatalogPath| ScopedPath { scope, path };
    let t = tables(scope);
    let previous = (state.chunk_count > 0).then_some(state.chunk_count);
    let count = chunk_count(built.entries.len() as u64, previous);
    let mut chunks = vec![Chunk::default(); count as usize];
    for entry in &built.entries {
        chunks[chunk_of(state.key.as_bytes(), &entry.id, count) as usize]
            .entries
            .push(entry.clone());
    }
    let plains: Vec<Vec<u8>> = chunks.iter().map(Chunk::encode).collect();
    let hashes: Vec<[u8; 32]> = plains
        .iter()
        .map(|p| shelfgauge_core::catalog::chunk_hash(p))
        .collect();
    let stored = chunk_hashes(&userdata.lock(), scope)?;
    let mut sent = 0;
    for (n, (plain, hash)) in plains.iter().zip(&hashes).enumerate() {
        let n = n as u32;
        if stored.get(&n).is_some_and(|h| h.as_slice() == hash) {
            continue;
        }
        let path = place(CatalogPath::Chunk(n));
        let blob =
            seal(&library.library_id, &state.key, path, b"", plain).map_err(ClientError::from)?;
        client.put_catalog_blob(&library.token, path, &blob)?;
        userdata.lock().execute(
            &format!(
                "INSERT INTO {} (number, sha256) VALUES (?1, ?2)
                 ON CONFLICT (number) DO UPDATE SET sha256 = excluded.sha256",
                t.chunks
            ),
            params![n, hash.as_slice()],
        )?;
        sent += 1;
    }
    let identity = index_identity(state.key_id, built.entries.len(), &hashes, window.as_ref());
    let outcome = if state.index_hash.as_deref() == Some(identity.as_slice()) {
        Outcome::Unchanged
    } else {
        let generation = (state.generation + 1).max(now_millis());
        // Kept before the upload: a failed upload never reuses a generation.
        userdata.lock().execute(
            &format!(
                "UPDATE {} SET generation = ?1, chunk_count = ?2 WHERE id = 1",
                t.catalog
            ),
            params![generation as i64, count],
        )?;
        let plain = Index::new(generation, built.entries.len() as u32, &plains)
            .with_window(window)
            .encode();
        let header = header().map_err(ClientError::from)?;
        let path = place(CatalogPath::Index);
        let blob = seal(&library.library_id, &state.key, path, &header, &plain)
            .map_err(ClientError::from)?;
        client.put_catalog_blob(&library.token, path, &blob)?;
        userdata.lock().execute(
            &format!("UPDATE {} SET index_hash = ?1 WHERE id = 1", t.catalog),
            [identity.as_slice()],
        )?;
        Outcome::Uploaded {
            chunks: sent,
            generation,
        }
    };
    clean_up(userdata, library, client, scope, count, built)?;
    Ok(outcome)
}

/// Deletes the hub's blobs of the catalog `scope` its index no longer names: chunks at
/// or above `count`, thumbnails of books no longer in it (or of an old catalog key).
/// The other catalog's blobs are never touched.
fn clean_up(
    userdata: &crate::annotations::store::UserData,
    library: &HubLibrary,
    client: &HubClient,
    scope: Scope,
    count: u32,
    built: &Built,
) -> Result<(), SyncError> {
    let t = tables(scope);
    let paths = match scope {
        Scope::Members => client.catalog_paths(&library.token)?,
        Scope::Audience => client.audience_paths(&library.token)?,
    };
    for path in paths {
        let stale = match path {
            CatalogPath::Index => false,
            CatalogPath::Chunk(n) => n >= count,
            CatalogPath::Thumbnail(id) => !built.covers.contains_key(&id),
        };
        if !stale {
            continue;
        }
        client.delete_catalog_blob(&library.token, ScopedPath { scope, path })?;
        let conn = userdata.lock();
        match path {
            CatalogPath::Chunk(n) => {
                conn.execute(&format!("DELETE FROM {} WHERE number = ?1", t.chunks), [n])?;
            }
            CatalogPath::Thumbnail(id) => {
                conn.execute(
                    &format!("DELETE FROM {} WHERE cover_id = ?1", t.covers),
                    [id.as_bytes().as_slice()],
                )?;
            }
            CatalogPath::Index => {}
        }
    }
    // Chunk hashes beyond the count that the hub never had.
    userdata.lock().execute(
        &format!("DELETE FROM {} WHERE number >= ?1", t.chunks),
        [count],
    )?;
    Ok(())
}

/// What [`sync_audience`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudienceOutcome {
    /// The hub keeps no catalogs of this format.
    Unsupported,
    /// Nobody is granted access: there is no audience catalog (its blobs on the hub,
    /// if any, were deleted: this many).
    NoGrants(usize),
    /// No audience key yet (made at the first **Allow**).
    NoKey,
    /// Nothing changed (thumbnails uploaded: this many).
    Unchanged(usize),
    /// Uploaded: chunks sent, the index's generation, thumbnails uploaded.
    Uploaded {
        /// Chunks uploaded.
        chunks: usize,
        /// The new generation.
        generation: u64,
        /// Thumbnails uploaded.
        thumbnails: usize,
    },
}

/// The thumbnails of the audience catalog uploaded in one call of [`sync_audience`]:
/// those of the Explore page's first view first, within the budget the members'
/// thumbnails share ([`uploaded_cover_usage`]).
pub const AUDIENCE_THUMBNAILS_PER_ROUND: usize = 100;

/// Builds the audience catalog (V3 Phase 51) from the folders shown to other
/// libraries ([`showcase::audience_marks`]) and uploads what changed under `a/`, with
/// the contact window `window` in its index, sealed under the current audience key
/// ([`super::audience`]); then up to [`AUDIENCE_THUMBNAILS_PER_ROUND`] thumbnails the
/// hub lacks, made by `thumbnail` (a book's JPEG), while the budget the members'
/// thumbnails share has room: `max_count` thumbnails and `max_percent` of the
/// library's byte quota (the hub's `quotas.max_bytes`; none without one).
///
/// It exists only while someone is granted access (*strict for now*): with no grant
/// every `a/` blob is deleted and the state forgotten. Entries carry no publication id
/// (the members' publications are no business of outsiders, nor of the hub through
/// them). Runs blocking HTTP.
#[allow(clippy::too_many_arguments)]
pub fn sync_audience(
    userdata: &crate::annotations::store::UserData,
    index: &Connection,
    library: &HubLibrary,
    client: &HubClient,
    window: Option<ContactWindow>,
    max_count: u64,
    max_percent: u64,
    thumbnail: impl Fn(i64) -> Option<Vec<u8>>,
) -> Result<AudienceOutcome, SyncError> {
    let info = client.info_recent(ROUND_INFO_AGE)?;
    let quota = info.quotas.as_ref().map_or(0, |q| q.max_bytes);
    let max_bytes = (quota > 0).then(|| quota / 100 * max_percent);
    if !info
        .catalog_formats
        .is_some_and(|range| range.contains(CATALOG_FORMAT_VERSION))
    {
        return Ok(AudienceOutcome::Unsupported);
    }
    let (granted, current) = {
        let conn = userdata.lock();
        (
            super::audience::has_grants(&conn)?,
            super::audience::current_key(&conn)?,
        )
    };
    if !granted {
        let paths = client.audience_paths(&library.token)?;
        for path in &paths {
            client.delete_catalog_blob(&library.token, ScopedPath::audience(*path))?;
        }
        forget(&userdata.lock(), Scope::Audience)?;
        if !paths.is_empty() {
            tracing::info!(
                blobs = paths.len(),
                "the audience catalog was deleted on the hub: nobody has access"
            );
        }
        return Ok(AudienceOutcome::NoGrants(paths.len()));
    }
    let Some((key_id, audience_key)) = current else {
        return Ok(AudienceOutcome::NoKey);
    };
    let (state, marks) = {
        let conn = userdata.lock();
        (
            state_for(&conn, Scope::Audience, key_id)?,
            showcase::audience_marks(&conn)?,
        )
    };
    let built = build(index, &marks, &HashMap::new(), &state.key)?;
    let header = || {
        audience_catalog_header(
            &library.library_id,
            key_id,
            &AccountKey::new(audience_key),
            &state.key,
        )
    };
    let outcome = upload(
        userdata,
        library,
        client,
        Scope::Audience,
        &state,
        &built,
        window,
        header,
    )?;
    let thumbnails = audience_thumbnails(
        userdata, library, client, &state.key, &built, max_count, max_bytes, thumbnail,
    )?;
    Ok(match outcome {
        Outcome::Uploaded { chunks, generation } => {
            tracing::info!(
                books = built.entries.len(),
                chunks,
                thumbnails,
                "audience catalog uploaded to the hub"
            );
            AudienceOutcome::Uploaded {
                chunks,
                generation,
                thumbnails,
            }
        }
        _ => {
            if thumbnails > 0 {
                tracing::info!(count = thumbnails, "audience thumbnails uploaded");
            }
            AudienceOutcome::Unchanged(thumbnails)
        }
    })
}

/// Uploads up to [`AUDIENCE_THUMBNAILS_PER_ROUND`] thumbnails of the audience catalog
/// the hub lacks, newest books first, within the shared budget; how many went up.
#[allow(clippy::too_many_arguments)]
fn audience_thumbnails(
    userdata: &crate::annotations::store::UserData,
    library: &HubLibrary,
    client: &HubClient,
    key: &CatalogKey,
    built: &Built,
    max_count: u64,
    max_bytes: Option<u64>,
    thumbnail: impl Fn(i64) -> Option<Vec<u8>>,
) -> Result<usize, SyncError> {
    let (uploaded, (count, bytes)) = {
        let conn = userdata.lock();
        (
            uploaded_covers_in(&conn, Scope::Audience)?,
            uploaded_cover_usage(&conn)?,
        )
    };
    let mut room_count = max_count.saturating_sub(count);
    let mut room_bytes = max_bytes.map(|max| max.saturating_sub(bytes));
    let mut order: Vec<&Entry> = built.entries.iter().filter(|e| e.cover.is_some()).collect();
    order.sort_by(|a, b| b.added.cmp(&a.added).then_with(|| a.id.cmp(&b.id)));
    let mut made = 0;
    for entry in order {
        if made >= AUDIENCE_THUMBNAILS_PER_ROUND || room_count == 0 || room_bytes == Some(0) {
            break;
        }
        let cover = entry.cover.expect("filtered");
        if uploaded.contains(&cover) {
            continue;
        }
        let Some(&book) = built.covers.get(&cover) else {
            continue;
        };
        let Some(jpeg) = thumbnail(book) else {
            continue;
        };
        let path = ScopedPath::audience(CatalogPath::Thumbnail(cover));
        let blob = seal(&library.library_id, key, path, b"", &jpeg).map_err(ClientError::from)?;
        if let Some(room) = room_bytes.as_mut() {
            if (blob.len() as u64) > *room {
                break;
            }
            *room -= blob.len() as u64;
        }
        match client.put_catalog_blob(&library.token, path, &blob) {
            Ok(()) => {}
            Err(e) if matches!(e.code(), Some("quota_exceeded" | "hub_full")) => break,
            Err(e) => return Err(e.into()),
        }
        cover_uploaded_in(
            &userdata.lock(),
            Scope::Audience,
            &cover,
            blob.len() as u64,
            crate::annotations::now(),
        )?;
        room_count -= 1;
        made += 1;
    }
    Ok(made)
}
