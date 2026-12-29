//! The user-data database, `.shelfgauge/userdata.sqlite`: profiles, annotations and
//! reading positions.
//!
//! It is separate from the index (`library.db`), has its own `user_version`
//! migrations and is used through one connection behind a mutex ([`UserData`]): the
//! data is small and writes are rare. Functions take a [`Connection`] and never open a
//! transaction of their own unless they say so.
//!
//! Annotations and positions belong to a profile ([`ProfileId`]); the functions for one
//! person take it, and an id of another profile's annotation behaves as "not found".
//! The library-wide maintenance (groups, removal, restore, purge, re-anchoring) works
//! on content keys for all profiles at once.
//!
//! Rows are grouped by the book's content key. Deletion is soft (`deleted_at`): rows
//! deleted by the user stay as tombstones, rows of a removed book are restored when it
//! comes back and purged after the retention period.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::anchor::{Anchor, Quote};
use super::{Annotation, BookSnapshot, DeletedReason};
use crate::format::model::BlockId;
use crate::profiles::ProfileId;
use crate::storage::{StorageError, migrations, open_wal};

/// Schema migrations of the user-data database; index `i` upgrades version `i` to
/// `i + 1`. Append only: user data cannot be rebuilt.
const MIGRATIONS: &[&str] = &[
    V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11, V12, V13, V14, V15, V16, V17, V18, V19, V20, V21,
    V22, V23, V24, V25, V26, V27, V28, V29, V30, V31, V32,
];

/// Version 1: annotations and reading positions.
///
/// - `id` is a UUID; `book_key` the content key; `book_id` a hint only.
/// - Blocks are ordinals (`b12` → 12), offsets code points of rendered text.
/// - Times are Unix seconds.
const V1: &str = r#"
CREATE TABLE annotations (
    id             TEXT    PRIMARY KEY,
    book_key       BLOB    NOT NULL,
    book_id        INTEGER NOT NULL,
    start_block    INTEGER NOT NULL,
    start_offset   INTEGER NOT NULL,
    end_block      INTEGER NOT NULL,
    end_offset     INTEGER NOT NULL,
    text           TEXT    NOT NULL,
    prefix         TEXT    NOT NULL,
    suffix         TEXT    NOT NULL,
    section_title  TEXT,
    book_title     TEXT    NOT NULL,
    book_authors   TEXT    NOT NULL,
    anchor_lost    INTEGER NOT NULL DEFAULT 0 CHECK (anchor_lost IN (0, 1)),
    note           TEXT,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    deleted_at     INTEGER,
    deleted_reason TEXT CHECK (deleted_reason IN ('user', 'book_removed'))
);

CREATE INDEX annotations_book ON annotations (book_key, start_block, start_offset);

CREATE TABLE reading_positions (
    book_key       BLOB    PRIMARY KEY,
    book_id        INTEGER NOT NULL,
    block          INTEGER NOT NULL,
    offset         INTEGER NOT NULL DEFAULT 0,
    suffix         TEXT    NOT NULL,
    progress       INTEGER NOT NULL,
    book_title     TEXT    NOT NULL,
    book_authors   TEXT    NOT NULL,
    updated_at     INTEGER NOT NULL,
    deleted_at     INTEGER,
    deleted_reason TEXT CHECK (deleted_reason IN ('book_removed'))
);
"#;

/// Version 2: `reading_positions.dismissed_at`, set when a book is removed from the
/// "Currently reading" list; the next saved position clears it.
const V2: &str = r#"
ALTER TABLE reading_positions ADD COLUMN dismissed_at INTEGER;
"#;

/// Version 3: profiles (see [`crate::profiles`]) and their sessions; annotations and
/// reading positions get a `profile_id`, the existing rows go to the owner profile
/// (id 1, created here).
///
/// Both tables are rebuilt (SQLite's documented procedure): a column with a
/// `REFERENCES` clause cannot be added with a non-NULL default while foreign keys are
/// on. `profiles.name` is unique ignoring ASCII case; the store also compares names
/// with Unicode lowercasing.
const V3: &str = r#"
CREATE TABLE profiles (
    id             INTEGER PRIMARY KEY,
    name           TEXT    NOT NULL COLLATE NOCASE UNIQUE,
    color          INTEGER NOT NULL DEFAULT 0 CHECK (color BETWEEN 0 AND 7),
    role           TEXT    NOT NULL CHECK (role IN ('admin', 'reader')),
    pin_hash       TEXT,
    share_activity INTEGER NOT NULL DEFAULT 0 CHECK (share_activity IN (0, 1)),
    settings       TEXT,
    sort           INTEGER NOT NULL DEFAULT 0,
    created_at     INTEGER NOT NULL
);

INSERT INTO profiles (id, name, color, role, created_at) VALUES (1, 'Me', 0, 'admin', unixepoch());

CREATE TABLE profile_sessions (
    token_hash   BLOB    PRIMARY KEY,
    profile_id   INTEGER NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    created_at   INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
);

CREATE INDEX profile_sessions_profile ON profile_sessions (profile_id);

CREATE TABLE annotations_new (
    id             TEXT    PRIMARY KEY,
    profile_id     INTEGER NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    book_key       BLOB    NOT NULL,
    book_id        INTEGER NOT NULL,
    start_block    INTEGER NOT NULL,
    start_offset   INTEGER NOT NULL,
    end_block      INTEGER NOT NULL,
    end_offset     INTEGER NOT NULL,
    text           TEXT    NOT NULL,
    prefix         TEXT    NOT NULL,
    suffix         TEXT    NOT NULL,
    section_title  TEXT,
    book_title     TEXT    NOT NULL,
    book_authors   TEXT    NOT NULL,
    anchor_lost    INTEGER NOT NULL DEFAULT 0 CHECK (anchor_lost IN (0, 1)),
    note           TEXT,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    deleted_at     INTEGER,
    deleted_reason TEXT CHECK (deleted_reason IN ('user', 'book_removed'))
);

INSERT INTO annotations_new
    SELECT id, 1, book_key, book_id, start_block, start_offset, end_block, end_offset, text,
           prefix, suffix, section_title, book_title, book_authors, anchor_lost, note,
           created_at, updated_at, deleted_at, deleted_reason
      FROM annotations;
DROP TABLE annotations;
ALTER TABLE annotations_new RENAME TO annotations;

CREATE INDEX annotations_book ON annotations (profile_id, book_key, start_block, start_offset);
CREATE INDEX annotations_key ON annotations (book_key);

CREATE TABLE reading_positions_new (
    profile_id     INTEGER NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    book_key       BLOB    NOT NULL,
    book_id        INTEGER NOT NULL,
    block          INTEGER NOT NULL,
    offset         INTEGER NOT NULL DEFAULT 0,
    suffix         TEXT    NOT NULL,
    progress       INTEGER NOT NULL,
    book_title     TEXT    NOT NULL,
    book_authors   TEXT    NOT NULL,
    updated_at     INTEGER NOT NULL,
    deleted_at     INTEGER,
    deleted_reason TEXT CHECK (deleted_reason IN ('book_removed')),
    dismissed_at   INTEGER,
    PRIMARY KEY (profile_id, book_key)
);

INSERT INTO reading_positions_new
    SELECT 1, book_key, book_id, block, offset, suffix, progress, book_title, book_authors,
           updated_at, deleted_at, deleted_reason, dismissed_at
      FROM reading_positions;
DROP TABLE reading_positions;
ALTER TABLE reading_positions_new RENAME TO reading_positions;

CREATE INDEX reading_positions_recent ON reading_positions (profile_id, updated_at);
CREATE INDEX reading_positions_key ON reading_positions (book_key);
"#;

/// Version 4: profile passwords (login from other devices) and session levels.
///
/// - `password_hash` is an argon2id PHC string; `password_changed_at` Unix seconds.
/// - `level`: `0` = a local session (no secret or a PIN), `1` = logged in with the
///   password; `remote`: created by a request from another device. Existing sessions
///   become local ones, so they never serve a remote request.
const V4: &str = r#"
ALTER TABLE profiles ADD COLUMN password_hash TEXT;
ALTER TABLE profiles ADD COLUMN password_changed_at INTEGER;
ALTER TABLE profile_sessions ADD COLUMN level INTEGER NOT NULL DEFAULT 0 CHECK (level IN (0, 1));
ALTER TABLE profile_sessions ADD COLUMN remote INTEGER NOT NULL DEFAULT 0 CHECK (remote IN (0, 1));
"#;

/// Version 5: the hub (see [`crate::hub_client`]).
///
/// - `hub_accounts`: a profile's hub account (at most one): the hub it was made on,
///   the public account id (16 bytes), the account key (32 bytes) and its id, this
///   instance's device id and token, the recovery code until the person confirms they
///   saved it, and the sync state (`last_seq` pulled, last success and error).
/// - `hub_shelf`: the books on the profile's shelf, from this instance or pulled from
///   the account's other instances. `book_key` is the content key; `publication_id`
///   and `cipher_key` (the publication's book key) are set once it is published;
///   `own` = published by this instance; `state`: `uploading`, `published`, `expired`
///   or `removing` (the hub's copy is still to be deleted); `updated_at` orders
///   changes of the shelf item.
/// - `hub_outbox`: changes still to push, by kind and key (an annotation id as text,
///   a content key as blob). Triggers add annotations and positions of shelf books;
///   `book_removed` deletions are not pushed (the book may come back).
const V5: &str = r#"
CREATE TABLE hub_accounts (
    profile_id    INTEGER PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,
    hub_url       TEXT    NOT NULL,
    account_id    BLOB    NOT NULL,
    account_key   BLOB    NOT NULL,
    key_id        INTEGER NOT NULL DEFAULT 1,
    device_id     INTEGER NOT NULL,
    device_token  TEXT    NOT NULL,
    recovery_code TEXT,
    created_at    INTEGER NOT NULL,
    last_seq      INTEGER NOT NULL DEFAULT 0,
    synced_at     INTEGER,
    sync_error    TEXT
);

CREATE TABLE hub_shelf (
    profile_id     INTEGER NOT NULL REFERENCES hub_accounts (profile_id) ON DELETE CASCADE,
    book_key       BLOB    NOT NULL,
    publication_id BLOB,
    cipher_key     BLOB,
    own            INTEGER NOT NULL DEFAULT 0 CHECK (own IN (0, 1)),
    kind           TEXT    NOT NULL DEFAULT 'upload' CHECK (kind IN ('upload', 'file')),
    state          TEXT    NOT NULL CHECK (state IN ('uploading', 'published', 'expired', 'removing')),
    instance       TEXT    NOT NULL,
    title          TEXT    NOT NULL,
    authors        TEXT    NOT NULL,
    published_at   INTEGER,
    updated_at     INTEGER NOT NULL,
    PRIMARY KEY (profile_id, book_key)
);

CREATE TABLE hub_outbox (
    profile_id INTEGER NOT NULL REFERENCES hub_accounts (profile_id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL CHECK (kind IN ('shelf_item', 'annotation', 'position')),
    key        ANY     NOT NULL,
    PRIMARY KEY (profile_id, kind, key)
) STRICT;

CREATE TRIGGER hub_outbox_annotation_insert AFTER INSERT ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'annotation', NEW.id);
END;

CREATE TRIGGER hub_outbox_annotation_update AFTER UPDATE ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'annotation', NEW.id);
END;

CREATE TRIGGER hub_outbox_position_insert AFTER INSERT ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'position', NEW.book_key);
END;

CREATE TRIGGER hub_outbox_position_update AFTER UPDATE ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'position', NEW.book_key);
END;
"#;

/// Version 6 (0.21): the library on the hub with its members' accounts (Phase 30)
/// replaces one hub account per profile.
///
/// - `hub_legacy_accounts`: what a last pull of a 0.18–0.20 account needs (its hub,
///   key, device token and cursor), kept until that pull is done or the hub says the
///   account is gone; then the row goes.
/// - `hub_library`: the library on its hub (at most one row): the hub, the library's
///   public id, handle and token.
/// - `hub_library_keys`: every generation of the library key, the newest current.
/// - `hub_accounts`: a profile's account in the library: `owner` (the owner profile)
///   or `reader`; its public id once the hub has it (a new person's account exists
///   only after the invite is redeemed), the account key, the address's name part, the
///   pending invite (`invite_kind` `new` or `reset`), `keys_sent` (the newest library
///   key generation pushed into it), what the hub's account list said last (`devices`,
///   `last_seen_at`, `gone_at` when it was missing: left or expired) and the sync
///   state.
/// - `hub_removals`: accounts and invites still to delete on the hub (the profile is
///   gone already).
/// - `hub_shelf` and `hub_outbox` as in version 5, emptied: the old publications do
///   not open any more.
/// - `profiles.hub_only`: a profile made by an invite, not in the picker or on
///   `/login`.
const V6: &str = r#"
CREATE TABLE hub_legacy_accounts (
    profile_id   INTEGER PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,
    hub_url      TEXT    NOT NULL,
    account_key  BLOB    NOT NULL,
    device_token TEXT    NOT NULL,
    last_seq     INTEGER NOT NULL
);

INSERT INTO hub_legacy_accounts (profile_id, hub_url, account_key, device_token, last_seq)
    SELECT profile_id, hub_url, account_key, device_token, last_seq FROM hub_accounts;

DROP TRIGGER hub_outbox_annotation_insert;
DROP TRIGGER hub_outbox_annotation_update;
DROP TRIGGER hub_outbox_position_insert;
DROP TRIGGER hub_outbox_position_update;
DROP TABLE hub_outbox;
DROP TABLE hub_shelf;
DROP TABLE hub_accounts;

CREATE TABLE hub_library (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    hub_url    TEXT    NOT NULL,
    library_id BLOB    NOT NULL,
    handle     TEXT    NOT NULL,
    token      TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE hub_library_keys (
    key_id     INTEGER PRIMARY KEY,
    key        BLOB    NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE hub_accounts (
    profile_id        INTEGER PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,
    role              TEXT    NOT NULL CHECK (role IN ('owner', 'reader')),
    account_id        BLOB,
    account_key       BLOB    NOT NULL,
    name              TEXT,
    invite_id         BLOB,
    invite_kind       TEXT    CHECK (invite_kind IN ('new', 'reset')),
    invite_expires_at INTEGER,
    keys_sent         INTEGER NOT NULL DEFAULT 0,
    devices           INTEGER NOT NULL DEFAULT 0,
    last_seen_at      INTEGER,
    gone_at           INTEGER,
    created_at        INTEGER NOT NULL,
    last_seq          INTEGER NOT NULL DEFAULT 0,
    synced_at         INTEGER,
    sync_error        TEXT
);

CREATE TABLE hub_removals (
    public_id BLOB    PRIMARY KEY,
    kind      TEXT    NOT NULL CHECK (kind IN ('account', 'invite'))
);

CREATE TABLE hub_shelf (
    profile_id     INTEGER NOT NULL REFERENCES hub_accounts (profile_id) ON DELETE CASCADE,
    book_key       BLOB    NOT NULL,
    publication_id BLOB,
    cipher_key     BLOB,
    own            INTEGER NOT NULL DEFAULT 0 CHECK (own IN (0, 1)),
    kind           TEXT    NOT NULL DEFAULT 'upload' CHECK (kind IN ('upload', 'file')),
    state          TEXT    NOT NULL CHECK (state IN ('uploading', 'published', 'expired', 'removing')),
    instance       TEXT    NOT NULL,
    title          TEXT    NOT NULL,
    authors        TEXT    NOT NULL,
    published_at   INTEGER,
    updated_at     INTEGER NOT NULL,
    PRIMARY KEY (profile_id, book_key)
);

CREATE TABLE hub_outbox (
    profile_id INTEGER NOT NULL REFERENCES hub_accounts (profile_id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL CHECK (kind IN ('shelf_item', 'annotation', 'position')),
    key        ANY     NOT NULL,
    PRIMARY KEY (profile_id, kind, key)
) STRICT;

CREATE TRIGGER hub_outbox_annotation_insert AFTER INSERT ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'annotation', NEW.id);
END;

CREATE TRIGGER hub_outbox_annotation_update AFTER UPDATE ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'annotation', NEW.id);
END;

CREATE TRIGGER hub_outbox_position_insert AFTER INSERT ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'position', NEW.book_key);
END;

CREATE TRIGGER hub_outbox_position_update AFTER UPDATE ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'position', NEW.book_key);
END;

ALTER TABLE profiles ADD COLUMN hub_only INTEGER NOT NULL DEFAULT 0 CHECK (hub_only IN (0, 1));
"#;

/// Version 7: the folders an admin opened for the library's Showcase (the catalog
/// on the hub), kept by path (`hub_client::showcase`).
///
/// - `kind` `dir`: `path` a directory relative to the library root (`""` the root),
///   `inner` empty; `kind` `zip`: `path` the archive's container path, `inner` a
///   directory inside it (`""` the whole archive). `/`-separated, no slash around.
/// - Kept when the hub is turned off; a mark whose folder is gone stays until the
///   admin forgets it.
const V7: &str = r#"
CREATE TABLE showcase_folders (
    kind      TEXT    NOT NULL CHECK (kind IN ('dir', 'zip')),
    path      TEXT    NOT NULL,
    inner     TEXT    NOT NULL DEFAULT '',
    marked_at INTEGER NOT NULL,
    PRIMARY KEY (kind, path, inner)
) STRICT;
"#;

/// Version 8: the library's catalog on its hub (`hub_client::catalog_sync`).
///
/// - `hub_catalog` (one row): the catalog key, the library key generation it is sealed
///   under, the last uploaded index's generation (Unix milliseconds or higher, so it grows
///   even after this state is lost) and chunk count, and `index_hash`: what that index
///   lists (key generation, entry count, chunk hashes), so an index whose upload failed
///   is sent again.
/// - `hub_catalog_chunks`: the SHA-256 of each chunk's plaintext on the hub, so only
///   changed chunks are uploaded; `hub_catalog_covers` the thumbnails on the hub.
/// - `hub_requests`: members' requests pulled from their accounts, kept until answered
///   (`kind` `book_request` or `cover_request`, `plain` the record's plaintext).
const V8: &str = r#"
CREATE TABLE hub_catalog (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    catalog_key  BLOB    NOT NULL,
    key_id       INTEGER NOT NULL,
    generation   INTEGER NOT NULL DEFAULT 0,
    chunk_count  INTEGER NOT NULL DEFAULT 0,
    index_hash   BLOB
);

CREATE TABLE hub_catalog_chunks (
    number INTEGER PRIMARY KEY,
    sha256 BLOB    NOT NULL
);

CREATE TABLE hub_catalog_covers (
    cover_id    BLOB    PRIMARY KEY,
    uploaded_at INTEGER NOT NULL
);

CREATE TABLE hub_requests (
    profile_id INTEGER NOT NULL REFERENCES hub_accounts (profile_id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL CHECK (kind IN ('book_request', 'cover_request')),
    record_id  TEXT    NOT NULL,
    plain      BLOB    NOT NULL,
    pulled_at  INTEGER NOT NULL,
    PRIMARY KEY (profile_id, kind, record_id)
);
"#;

/// Version 9: the finished mark, `reading_positions.finished_at` (Unix seconds, `NULL`
/// = not finished), set and cleared by hand; the progress is never changed by it.
///
/// Positions at progress 1000 (the old **Mark as finished**, which set the progress,
/// or a book read to its last block) count as finished since their last save, so they
/// stay off "Currently reading". The hub outbox triggers need no change: an update of
/// the row already queues the position.
const V9: &str = r#"
ALTER TABLE reading_positions ADD COLUMN finished_at INTEGER;
UPDATE reading_positions SET finished_at = updated_at
 WHERE progress >= 1000 AND deleted_at IS NULL;
"#;

/// Version 10: `hub_catalog_covers.size`, the sealed size of a thumbnail on the hub
/// (`NULL`: uploaded before, size not known), so the thumbnails made ahead of the
/// members' requests keep to their share of the library's quota.
const V10: &str = r#"
ALTER TABLE hub_catalog_covers ADD COLUMN size INTEGER;
"#;

/// Version 11: `annotations.place_note`, a note on a place without selected text
/// (listed with the quotes, unlike a bookmark with a note). The hub outbox triggers
/// need no change: an update of the row already queues the annotation.
const V11: &str = r#"
ALTER TABLE annotations ADD COLUMN place_note INTEGER NOT NULL DEFAULT 0
    CHECK (place_note IN (0, 1));
"#;

/// Version 12 (V3, 0.26): the library forgets its V2 hub (V3 concept, decision 12: a
/// V3 hub starts empty, libraries register and invite their members again). Every hub
/// table is emptied and the last pull of 0.18–0.20 accounts goes; the books, profiles,
/// annotations, positions and the Showcase's folders stay. Profiles made by invites
/// (`hub_only`) stay too, with their marks, for the admin to invite again or delete.
const V12: &str = r#"
DROP TABLE hub_legacy_accounts;
DELETE FROM hub_requests;
DELETE FROM hub_outbox;
DELETE FROM hub_shelf;
DELETE FROM hub_removals;
DELETE FROM hub_accounts;
DELETE FROM hub_library_keys;
DELETE FROM hub_library;
DELETE FROM hub_catalog;
DELETE FROM hub_catalog_chunks;
DELETE FROM hub_catalog_covers;
"#;

/// Version 13: `hub_accounts.name_sent`, the library's name last sent into the account
/// with its `library_key` records (`NULL`: none yet), so every device learns the
/// library's name, however it came, and a rename reaches them.
const V13: &str = r#"
ALTER TABLE hub_accounts ADD COLUMN name_sent TEXT;
"#;

/// Version 14 (V3 Phase 42): the personal key.
///
/// - `hub_accounts.personal_key` and `personal_key_id`: the owner's personal key and
///   its generation (only the owner's: the library's computer is one of the owner's
///   devices and never a member's, V3 S6); made the first time a sync, a pairing or a
///   password needs it.
/// - The outbox takes annotations and positions of the owner only: what a member's
///   profile makes on this computer stays here (their personal records are sealed
///   under a key this library never holds), and the queued ones go.
/// - Everything on a hub shelf is queued again, with the owner's marks of those books:
///   a V3 hub of Phase 42 deleted the records of the old kinds, so the books go back
///   as `delivery` records and the owner's marks as personal ones.
const V14: &str = r#"
ALTER TABLE hub_accounts ADD COLUMN personal_key BLOB;
ALTER TABLE hub_accounts ADD COLUMN personal_key_id INTEGER;

DROP TRIGGER hub_outbox_annotation_insert;
DROP TRIGGER hub_outbox_annotation_update;
DROP TRIGGER hub_outbox_position_insert;
DROP TRIGGER hub_outbox_position_update;

CREATE TRIGGER hub_outbox_annotation_insert AFTER INSERT ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.role = 'owner')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'annotation', NEW.id);
END;

CREATE TRIGGER hub_outbox_annotation_update AFTER UPDATE ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.role = 'owner')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'annotation', NEW.id);
END;

CREATE TRIGGER hub_outbox_position_insert AFTER INSERT ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.role = 'owner')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'position', NEW.book_key);
END;

CREATE TRIGGER hub_outbox_position_update AFTER UPDATE ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.role = 'owner')
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'position', NEW.book_key);
END;

DELETE FROM hub_outbox
 WHERE kind IN ('annotation', 'position')
   AND profile_id NOT IN (SELECT profile_id FROM hub_accounts WHERE role = 'owner');

INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key)
SELECT profile_id, 'shelf_item', book_key FROM hub_shelf WHERE state <> 'removing';

INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key)
SELECT n.profile_id, 'annotation', n.id FROM annotations n
 WHERE n.deleted_reason IS NOT 'book_removed'
   AND EXISTS (SELECT 1 FROM hub_accounts a WHERE a.profile_id = n.profile_id AND a.role = 'owner')
   AND EXISTS (SELECT 1 FROM hub_shelf s
                WHERE s.profile_id = n.profile_id AND s.book_key = n.book_key AND s.state <> 'removing');

INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key)
SELECT r.profile_id, 'position', r.book_key FROM reading_positions r
 WHERE r.deleted_at IS NULL
   AND EXISTS (SELECT 1 FROM hub_accounts a WHERE a.profile_id = r.profile_id AND a.role = 'owner')
   AND EXISTS (SELECT 1 FROM hub_shelf s
                WHERE s.profile_id = r.profile_id AND s.book_key = r.book_key AND s.state <> 'removing');
"#;

/// Version 15 (V3 Phase 43): recovery and the account's end.
///
/// - `hub_accounts.expires_at` and `expiry_warning_at`: when a member's account
///   expires unless a device of theirs is used, and from when the admin is shown it,
///   as the hub's account list said last.
/// - `hub_accounts.delete_at`: the admin deleted the account and the hub deletes it
///   then (read only until; the person exports meanwhile); `delete_profile`: the
///   profile goes here too once the hub's account is gone.
/// - `hub_accounts.recovery_code`: a member's recovery code they trusted to the
///   library (off by default), handed over with **Reset hub password**.
const V15: &str = r#"
ALTER TABLE hub_accounts ADD COLUMN expires_at INTEGER;
ALTER TABLE hub_accounts ADD COLUMN expiry_warning_at INTEGER;
ALTER TABLE hub_accounts ADD COLUMN delete_at INTEGER;
ALTER TABLE hub_accounts ADD COLUMN delete_profile INTEGER NOT NULL DEFAULT 0;
ALTER TABLE hub_accounts ADD COLUMN recovery_code TEXT;
"#;

/// Version 16 (V3 Phase 44): the library deleted by its hub as unused.
///
/// - `hub_library.unused_delete_at`: when the hub deletes the library unless someone
///   signs in on a device or it publishes a book (from the hub; NULL once used).
/// - `hub_removed_unused`: the hub deleted it so (its token was refused after that
///   date) and its hub data here was cleared, for the page to say why; gone when the
///   library is put on a hub again.
const V16: &str = r#"
ALTER TABLE hub_library ADD COLUMN unused_delete_at INTEGER;
CREATE TABLE hub_removed_unused (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    removed_at INTEGER NOT NULL,
    days       INTEGER NOT NULL
);
"#;

/// Version 17 (V3 Phase 45): the contact window's history.
///
/// - `hub_presence`: the hours (Unix seconds / 3600, UTC) in which this computer
///   reached its hub ([`crate::hub_client::presence`]); kept for `[hub] window_weeks`,
///   forgotten with the library's hub data.
/// - Catalog format 3 (the index's contact window): every catalog blob is sealed
///   again, since a chunk or thumbnail of format 1 left on the hub would not open next
///   to an index of format 3 (the generation keeps growing).
const V17: &str = r#"
CREATE TABLE hub_presence (
    hour INTEGER PRIMARY KEY
);
DELETE FROM hub_catalog_chunks;
DELETE FROM hub_catalog_covers;
UPDATE hub_catalog SET index_hash = NULL;
"#;

/// Version 18 (V3 Phase 48): the library's key pairs and its card.
///
/// - `hub_library_keypairs`: the seeds of the library's seal, mail and signing key
///   pairs per generation (S33), in the clear like the token (the library has no
///   password; the data folder is the OS account's); a retired generation is kept a
///   while to open requests sealed to it ([`crate::hub_client::library_keys`]).
/// - `hub_card`: the card's text as the admin wrote it, and the hash of what was
///   last published.
/// - `hub_library.keys_differ`: the hub holds other keys of this library than these
///   (keys lost, or an old backup of the data folder): the operator must reset them.
const V18: &str = r#"
CREATE TABLE hub_library_keypairs (
    generation INTEGER PRIMARY KEY,
    seal       BLOB    NOT NULL,
    mail       BLOB    NOT NULL,
    signing    BLOB    NOT NULL,
    created_at INTEGER NOT NULL,
    retired_at INTEGER
);
CREATE TABLE hub_card (
    id             INTEGER PRIMARY KEY CHECK (id = 1),
    name           TEXT    NOT NULL DEFAULT '',
    description    TEXT    NOT NULL DEFAULT '',
    languages      TEXT    NOT NULL DEFAULT '',
    published_hash BLOB
);
ALTER TABLE hub_library ADD COLUMN keys_differ INTEGER NOT NULL DEFAULT 0;
"#;

/// Version 19 (V3 Phase 49): the library's mailbox.
///
/// - `hub_mailbox`: the records of the library's mailbox on the hub that it opened,
///   with the sender as the hub stamped it (account and library public ids, the
///   address at the pull) and the opened plaintext; kept until handled (Phase 50),
///   withdrawn or expired ([`crate::hub_client::mailbox`]).
/// - `hub_library.mailbox_seq`: the last mailbox sequence number pulled.
const V19: &str = r#"
CREATE TABLE hub_mailbox (
    record_id      TEXT    PRIMARY KEY,
    kind           TEXT    NOT NULL,
    sender_account TEXT    NOT NULL,
    sender_library TEXT    NOT NULL,
    sender_address TEXT    NOT NULL,
    generation     INTEGER NOT NULL,
    plain          BLOB    NOT NULL,
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL
);
ALTER TABLE hub_library ADD COLUMN mailbox_seq INTEGER NOT NULL DEFAULT 0;
"#;

/// Version 20 (V3 Phase 50): access to the library's catalog for people of other
/// libraries ([`crate::hub_client::access`]).
///
/// - `hub_card.mode`: `closed` (the default) or `on_request`, published with the card.
/// - `hub_mailbox.decision`: the admin's `allow`, `decline` or `block`, carried out
///   at the next round.
/// - `hub_grants`: one per person granted access (or being granted, or being
///   removed): the request it answered, its one-time key, the grant key, the read
///   token, the reply token and its expiry on the hub, the counter of messages sent
///   under the grant key, the address and name at the request.
/// - `hub_blocks`: the accounts the library blocks, with the address at the block
///   (the hub's list has ids).
/// - `hub_answered`: one-time keys of requests answered, kept `access_request_days`:
///   a request that comes back with one is not answered twice.
const V20: &str = r#"
ALTER TABLE hub_card ADD COLUMN mode TEXT NOT NULL DEFAULT 'closed';
ALTER TABLE hub_mailbox ADD COLUMN decision TEXT;
ALTER TABLE hub_library ADD COLUMN reconciled_at INTEGER NOT NULL DEFAULT 0;
CREATE TABLE hub_grants (
    account        TEXT    PRIMARY KEY,
    sender_library TEXT    NOT NULL,
    address        TEXT    NOT NULL,
    name           TEXT    NOT NULL,
    message        TEXT,
    request_id     TEXT    NOT NULL,
    one_time       BLOB    NOT NULL,
    grant_key      BLOB    NOT NULL,
    read_token     TEXT    NOT NULL,
    reply_token    TEXT    NOT NULL,
    reply_expires  INTEGER,
    n              INTEGER NOT NULL DEFAULT 0,
    state          TEXT    NOT NULL,
    created_at     INTEGER NOT NULL,
    granted_at     INTEGER
);
CREATE TABLE hub_blocks (
    account    TEXT    PRIMARY KEY,
    address    TEXT    NOT NULL,
    state      TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE hub_answered (
    one_time    BLOB    PRIMARY KEY,
    answered_at INTEGER NOT NULL
);
"#;

/// Version 21 (V3 Phase 51): the audience catalog for people of other libraries
/// ([`crate::hub_client::audience`], [`crate::hub_client::catalog_sync::sync_audience`]).
///
/// - `audience_folders`: the folders shown to other libraries, as `showcase_folders`
///   (closed by default, separate from the Showcase).
/// - `hub_audience_keys`: the audience key's generations: `current`, `sending` (a
///   change under way: sent to every grant before it becomes current) and `retired`.
/// - `hub_grants.audience_sent`: the highest generation the person was sent.
/// - `hub_audience_catalog`, `hub_audience_chunks`, `hub_audience_covers`: the
///   audience catalog's state, as `hub_catalog*` for the members' one.
/// - `hub_library.audience_change`: the admin asked for **Change audience key**.
const V21: &str = r#"
CREATE TABLE audience_folders (
    kind      TEXT    NOT NULL CHECK (kind IN ('dir', 'zip')),
    path      TEXT    NOT NULL,
    inner     TEXT    NOT NULL DEFAULT '',
    marked_at INTEGER NOT NULL,
    PRIMARY KEY (kind, path, inner)
) STRICT;
CREATE TABLE hub_audience_keys (
    key_id     INTEGER PRIMARY KEY,
    key        BLOB    NOT NULL,
    state      TEXT    NOT NULL CHECK (state IN ('current', 'sending', 'retired')),
    created_at INTEGER NOT NULL
);
ALTER TABLE hub_grants ADD COLUMN audience_sent INTEGER NOT NULL DEFAULT 0;
ALTER TABLE hub_library ADD COLUMN audience_change INTEGER NOT NULL DEFAULT 0;
CREATE TABLE hub_audience_catalog (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    catalog_key  BLOB    NOT NULL,
    key_id       INTEGER NOT NULL,
    generation   INTEGER NOT NULL DEFAULT 0,
    chunk_count  INTEGER NOT NULL DEFAULT 0,
    index_hash   BLOB
);
CREATE TABLE hub_audience_chunks (
    number INTEGER PRIMARY KEY,
    sha256 BLOB    NOT NULL
);
CREATE TABLE hub_audience_covers (
    cover_id    BLOB    PRIMARY KEY,
    uploaded_at INTEGER NOT NULL,
    size        INTEGER
);
"#;

/// Version 22 (V3 Phase 52): sharing books with people of other libraries
/// ([`crate::hub_client::sharing`]).
///
/// - `sharing`: the admin's switch **Share books with people who have access** (off by
///   default) with the books per person and day and the days a copy stays (`NULL`:
///   the hub's most); kept when the library leaves its hub, as the folder marks.
/// - `hub_lent`: the shared copies on the hub, one per book (its content key): the
///   publication, its book key, the audience key generation that sealed its header,
///   when it goes.
/// - `hub_shared`: the books given, per person and request (each request answered
///   once; the person's books of the day counted from here).
const V22: &str = r#"
CREATE TABLE sharing (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    enabled       INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    books_per_day INTEGER,
    copy_days     INTEGER
);
CREATE TABLE hub_lent (
    content_key    BLOB    PRIMARY KEY,
    publication    BLOB    NOT NULL,
    book_key       BLOB    NOT NULL,
    key_id         INTEGER NOT NULL,
    format_version INTEGER NOT NULL,
    title          TEXT    NOT NULL,
    authors        TEXT    NOT NULL,
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL
);
CREATE TABLE hub_shared (
    account    TEXT    NOT NULL,
    request_id TEXT    NOT NULL,
    book       TEXT    NOT NULL,
    outcome    TEXT    NOT NULL,
    at         INTEGER NOT NULL,
    PRIMARY KEY (account, request_id)
);
"#;

/// Version 23 (V3 Phase 53): letters to the library and its replies
/// ([`crate::hub_client::letters`]), the library's own **Sent**, never in the admin's
/// personal records.
///
/// - `hub_letters`: one row per letter, `direction` `in` (a letter to the library,
///   taken out of its mailbox) or `out` (its reply); `correspondent` the person's
///   public id; `record_id` the mailbox record of a letter in (what a reply names);
///   `mail_generation` and `mail_public` the person's mail key a letter in was opened
///   with (a reply is sealed to it); `sent_at` `NULL` while a reply waits for the
///   library's next round, `error` the hub's refusal of it.
const V23: &str = r#"
CREATE TABLE hub_letters (
    id              INTEGER PRIMARY KEY,
    direction       TEXT    NOT NULL CHECK (direction IN ('in', 'out')),
    letter_id       TEXT    NOT NULL,
    record_id       TEXT,
    correspondent   TEXT    NOT NULL,
    library         TEXT    NOT NULL,
    address         TEXT    NOT NULL,
    name            TEXT    NOT NULL,
    text            TEXT    NOT NULL,
    attachments     TEXT    NOT NULL DEFAULT '[]',
    in_reply_to     TEXT,
    mail_generation INTEGER,
    mail_public     BLOB,
    at              INTEGER NOT NULL,
    sent_at         INTEGER,
    error           TEXT,
    UNIQUE (direction, correspondent, letter_id)
);
CREATE INDEX hub_letters_correspondent ON hub_letters (correspondent, at);
"#;

/// Version 24 (V3 Phase 53.2): `hub_letters.quote`, the part of an earlier letter a
/// letter in quotes (empty: none), shown above its text on Dashboard → Letters.
const V24: &str = r#"
ALTER TABLE hub_letters ADD COLUMN quote TEXT NOT NULL DEFAULT '';
"#;

/// Version 25 (V3 Phase 48.1): the library's recovery code.
///
/// - `hub_vault`: the key from the library's recovery code that seals its vault on
///   the hub (never the code itself, nor its recovery login), the vault's revision on
///   the hub, the SHA-256 of what was uploaded last (a round uploads only a change)
///   and the last upload's refusal (`error`: the page says the vault is behind).
/// - `hub_restore`: a restore of a library from its code that waits for its delay on
///   the hub (no secret: the code is asked again to finish it); once the hub handed it
///   out, the library's id, new token and sealed vault until they are written here (so
///   a failure after the hub's answer loses nothing: the new token exists only here).
/// - `hub_library.owner_key_missing`: a restored library holds no personal key of the
///   owner (the vault never carries one); none is made until the owner brings it back
///   or starts their notes anew. `restored_at`: when the library was restored.
const V25: &str = r#"
CREATE TABLE hub_vault (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    vault_key     BLOB    NOT NULL,
    made_at       INTEGER NOT NULL,
    rev           INTEGER NOT NULL DEFAULT 0,
    uploaded_hash BLOB,
    uploaded_at   INTEGER,
    error         TEXT
);
CREATE TABLE hub_restore (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    hub_url    TEXT    NOT NULL,
    handle     TEXT    NOT NULL,
    started_at INTEGER NOT NULL,
    ready_at   INTEGER NOT NULL,
    library    BLOB,
    token      TEXT,
    vault      BLOB
);
ALTER TABLE hub_library ADD COLUMN owner_key_missing INTEGER NOT NULL DEFAULT 0;
ALTER TABLE hub_library ADD COLUMN restored_at INTEGER;
"#;

/// Version 26 (V3 Phase 53.4, concept section 3.8): no owner.
///
/// - `hub_accounts.on_this_computer`: the person chose this computer as one of their
///   devices (**Sign in to the hub on this computer**): the library keeps their
///   personal key, and their reading here goes to the hub (the outbox triggers fire
///   for them, as they did for the owner only). `device_id` and `device_token`: the
///   computer as a device of their account on the hub, through which their personal
///   records, pairings, name, password and devices go. The former owner keeps it on.
/// - `hub_accounts.hub_owner`: the hub still knows the account as its library's
///   owner (a library of 0.27 and before) until the library asks it to make it an
///   ordinary member account, once it holds a device token for it.
/// - `hub_accounts.role` goes (the triggers that read it are made again first).
/// - `hub_library.owner_key_missing` and `restored_at` go (V3 Phase 48.1's owner
///   branch): a restored library holds nobody's personal key.
/// - `admin_log`: the privileged acts on this computer (who, when, what; never a code,
///   a key or a password), kept 365 days.
/// - `export_moves`: the profiles whose Markdown export is still at the root of
///   `annotations/` (the first profile's, as the owner's was): the next start moves
///   its files into the profile's own folder.
const V26: &str = r#"
DROP TRIGGER hub_outbox_annotation_insert;
DROP TRIGGER hub_outbox_annotation_update;
DROP TRIGGER hub_outbox_position_insert;
DROP TRIGGER hub_outbox_position_update;

ALTER TABLE hub_accounts ADD COLUMN on_this_computer INTEGER NOT NULL DEFAULT 0;
ALTER TABLE hub_accounts ADD COLUMN device_id INTEGER;
ALTER TABLE hub_accounts ADD COLUMN device_token TEXT;
ALTER TABLE hub_accounts ADD COLUMN hub_owner INTEGER NOT NULL DEFAULT 0;
UPDATE hub_accounts SET on_this_computer = 1, hub_owner = 1 WHERE role = 'owner';
ALTER TABLE hub_accounts DROP COLUMN role;

CREATE TRIGGER hub_outbox_annotation_insert AFTER INSERT ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.on_this_computer = 1)
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'annotation', NEW.id);
END;

CREATE TRIGGER hub_outbox_annotation_update AFTER UPDATE ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.on_this_computer = 1)
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'annotation', NEW.id);
END;

CREATE TRIGGER hub_outbox_position_insert AFTER INSERT ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.on_this_computer = 1)
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'position', NEW.book_key);
END;

CREATE TRIGGER hub_outbox_position_update AFTER UPDATE ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.on_this_computer = 1)
BEGIN
    INSERT OR IGNORE INTO hub_outbox (profile_id, kind, key) VALUES (NEW.profile_id, 'position', NEW.book_key);
END;

ALTER TABLE hub_library DROP COLUMN owner_key_missing;
ALTER TABLE hub_library DROP COLUMN restored_at;

CREATE TABLE admin_log (
    id         INTEGER PRIMARY KEY,
    at         INTEGER NOT NULL,
    profile_id INTEGER,
    act        TEXT    NOT NULL,
    detail     TEXT    NOT NULL DEFAULT ''
);
CREATE INDEX admin_log_at ON admin_log (at);

CREATE TABLE export_moves (profile_id INTEGER PRIMARY KEY);
INSERT INTO export_moves (profile_id) SELECT id FROM profiles WHERE id = 1;
"#;

/// Version 27: the outbox triggers look for a change already waiting themselves. An
/// `OR IGNORE` inside a trigger does not hold when an upsert fires it (SQLite uses the
/// outer statement's conflict policy there): the second save of a position before the
/// first was pushed failed, and so did a pull of a record with a change waiting here.
const V27: &str = r#"
DROP TRIGGER hub_outbox_annotation_insert;
DROP TRIGGER hub_outbox_annotation_update;
DROP TRIGGER hub_outbox_position_insert;
DROP TRIGGER hub_outbox_position_update;

CREATE TRIGGER hub_outbox_annotation_insert AFTER INSERT ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.on_this_computer = 1)
BEGIN
    INSERT INTO hub_outbox (profile_id, kind, key)
    SELECT NEW.profile_id, 'annotation', NEW.id
     WHERE NOT EXISTS (
        SELECT 1 FROM hub_outbox
         WHERE profile_id = NEW.profile_id AND kind = 'annotation' AND key = NEW.id);
END;

CREATE TRIGGER hub_outbox_annotation_update AFTER UPDATE ON annotations
WHEN NEW.deleted_reason IS NOT 'book_removed' AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.on_this_computer = 1)
BEGIN
    INSERT INTO hub_outbox (profile_id, kind, key)
    SELECT NEW.profile_id, 'annotation', NEW.id
     WHERE NOT EXISTS (
        SELECT 1 FROM hub_outbox
         WHERE profile_id = NEW.profile_id AND kind = 'annotation' AND key = NEW.id);
END;

CREATE TRIGGER hub_outbox_position_insert AFTER INSERT ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.on_this_computer = 1)
BEGIN
    INSERT INTO hub_outbox (profile_id, kind, key)
    SELECT NEW.profile_id, 'position', NEW.book_key
     WHERE NOT EXISTS (
        SELECT 1 FROM hub_outbox
         WHERE profile_id = NEW.profile_id AND kind = 'position' AND key = NEW.book_key);
END;

CREATE TRIGGER hub_outbox_position_update AFTER UPDATE ON reading_positions
WHEN NEW.deleted_at IS NULL AND EXISTS (
    SELECT 1 FROM hub_shelf s
     WHERE s.profile_id = NEW.profile_id AND s.book_key = NEW.book_key AND s.state <> 'removing')
AND EXISTS (
    SELECT 1 FROM hub_accounts a WHERE a.profile_id = NEW.profile_id AND a.on_this_computer = 1)
BEGIN
    INSERT INTO hub_outbox (profile_id, kind, key)
    SELECT NEW.profile_id, 'position', NEW.book_key
     WHERE NOT EXISTS (
        SELECT 1 FROM hub_outbox
         WHERE profile_id = NEW.profile_id AND kind = 'position' AND key = NEW.book_key);
END;
"#;

/// Version 28 (V3 Phase 55): the library's automatic letters
/// ([`crate::hub_client::auto_letters`]).
///
/// - `letter_templates`: the templates the admin changed (`text` `NULL`: the default
///   one); an event without a row has its defaults.
/// - `hub_auto`: the events handled, one automatic letter per person, event and its
///   `ref` (a request's id, a date), also when its template was off.
/// - `hub_letters.event`: the event of an automatic letter (`NULL`: a person's letter or
///   the admin's reply); `to_name`: its recipient's name.
const V28: &str = r#"
CREATE TABLE letter_templates (
    event   TEXT    PRIMARY KEY,
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    text    TEXT
);
CREATE TABLE hub_auto (
    correspondent TEXT    NOT NULL,
    event         TEXT    NOT NULL,
    ref           TEXT    NOT NULL,
    at            INTEGER NOT NULL,
    PRIMARY KEY (correspondent, event, ref)
);
ALTER TABLE hub_letters ADD COLUMN event TEXT;
ALTER TABLE hub_letters ADD COLUMN to_name TEXT NOT NULL DEFAULT '';
"#;

/// Version 29 (V3 Phase 56.3): the marks of the library's mailbox, on each letter in and
/// shared by all admins.
///
/// - `hub_letters.read_at`: when an admin opened the conversation with the letter in it
///   (`NULL`: not read). The letters kept before count as read.
/// - `hub_letters.no_reply_at`: when an admin marked it **No reply needed** (`NULL`: it
///   waits for a reply, as long as none was written).
const V29: &str = r#"
ALTER TABLE hub_letters ADD COLUMN read_at INTEGER;
ALTER TABLE hub_letters ADD COLUMN no_reply_at INTEGER;
UPDATE hub_letters SET read_at = at WHERE direction = 'in';
"#;

/// Version 30 (V3 Phase 56.4): trusted libraries and the Automatic mode
/// ([`crate::hub_client::access`]).
///
/// - `hub_grants.origin`: who gave the access: `manual` (an admin), `trusted` (the
///   person's library is trusted) or `automatic`; `books`: whether the person may ask
///   for books too. Grants made before are an admin's, with books.
/// - `hub_mailbox.origin`: whose the recorded decision is, as above (`NULL`: an
///   admin's).
/// - `hub_removed`: the accounts whose access was removed, or whose request was
///   declined or blocked: their next request waits for an admin.
/// - `hub_trusted`: the trusted libraries by public id, the address when trusted, and
///   what their people get: `catalog`, or `books` (the catalog and books).
/// - `hub_card.automatic_since`: since when anyone who asks gets the catalog (`NULL`:
///   off); `trusted_cap`, `others_cap`: the most grants given without an admin per
///   trusted library, and to everyone else.
const V30: &str = r#"
ALTER TABLE hub_grants ADD COLUMN origin TEXT NOT NULL DEFAULT 'manual'
    CHECK (origin IN ('manual', 'trusted', 'automatic'));
ALTER TABLE hub_grants ADD COLUMN books INTEGER NOT NULL DEFAULT 1;
ALTER TABLE hub_mailbox ADD COLUMN origin TEXT;
CREATE TABLE hub_removed (
    account TEXT    PRIMARY KEY,
    address TEXT    NOT NULL,
    reason  TEXT    NOT NULL CHECK (reason IN ('removed', 'declined', 'blocked')),
    at      INTEGER NOT NULL
);
CREATE TABLE hub_trusted (
    library TEXT    PRIMARY KEY,
    address TEXT    NOT NULL,
    level   TEXT    NOT NULL CHECK (level IN ('catalog', 'books')),
    since   INTEGER NOT NULL
);
ALTER TABLE hub_card ADD COLUMN automatic_since INTEGER;
ALTER TABLE hub_card ADD COLUMN trusted_cap INTEGER NOT NULL DEFAULT 50;
ALTER TABLE hub_card ADD COLUMN others_cap INTEGER NOT NULL DEFAULT 200;
"#;

/// Version 31 (V3 Phase 58.1): people and libraries of other hubs
/// ([`crate::hub_client::elsewhere`]).
///
/// - `hub_mailbox`, `hub_grants`, `hub_blocks`: `hub`, the person's hub when it is another
///   one, and `hub_account`, their id there; `account`, `sender_account` and
///   `sender_library` are then network ids, and the address is a full one.
/// - `hub_grants.kept_at`: when their hub last said that the reply token is there.
/// - `hub_waits`: other hubs (by name) and people (by id) that calls failed for, how
///   often, and until when they are left alone.
const V31: &str = r#"
ALTER TABLE hub_mailbox ADD COLUMN hub TEXT;
ALTER TABLE hub_mailbox ADD COLUMN hub_account TEXT;
ALTER TABLE hub_grants ADD COLUMN hub TEXT;
ALTER TABLE hub_grants ADD COLUMN hub_account TEXT;
ALTER TABLE hub_grants ADD COLUMN kept_at INTEGER;
ALTER TABLE hub_blocks ADD COLUMN hub TEXT;
ALTER TABLE hub_blocks ADD COLUMN hub_account TEXT;
CREATE TABLE hub_waits (
    who   TEXT    PRIMARY KEY,
    tries INTEGER NOT NULL,
    until INTEGER NOT NULL
);
"#;

/// Version 32 (V3 Phase 58.2): letters with people of other hubs. `hub_letters.hub` and
/// `hub_account` as in V31; `correspondent` and `library` are then network ids, and the
/// address is a full one.
const V32: &str = r#"
ALTER TABLE hub_letters ADD COLUMN hub TEXT;
ALTER TABLE hub_letters ADD COLUMN hub_account TEXT;
"#;

/// The schema version this build creates and understands.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// The user-data database: one connection behind a mutex.
#[derive(Debug)]
pub struct UserData {
    conn: Mutex<Connection>,
}

impl UserData {
    /// Opens (creating and migrating if needed) the database at `path`, in WAL mode,
    /// with the members' sealed backup ([`crate::hub_client::backup`]) beside it.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge::annotations::store::{UserData, for_book};
    /// use shelfgauge::profiles::ProfileId;
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let data = UserData::open(&dir.path().join("userdata.sqlite")).unwrap();
    /// assert!(for_book(&data.lock(), ProfileId::FIRST, b"key").unwrap().is_empty());
    /// ```
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        let mut conn = open_wal(path)?;
        migrations::apply(&mut conn, MIGRATIONS)?;
        let backup = path.with_file_name(crate::hub_client::backup::BACKUP_FILE);
        crate::hub_client::backup::attach(&conn, &backup.to_string_lossy())?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// A migrated in-memory database (for tests).
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let mut conn = Connection::open_in_memory()?;
        crate::storage::configure(&conn)?;
        migrations::apply(&mut conn, MIGRATIONS)?;
        crate::hub_client::backup::attach(&conn, ":memory:")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// The connection, locked (call from a blocking thread).
    pub fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A new annotation, before it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAnnotation {
    /// The book it is made in.
    pub book: BookSnapshot,
    /// Where it is.
    pub anchor: Anchor,
    /// The text and its context (derived from the book).
    pub quote: Quote,
    /// The title of the section around the start.
    pub section_title: Option<String>,
    /// The note.
    pub note: Option<String>,
    /// Whether this is a note on a place (no selected text).
    pub place_note: bool,
}

const COLUMNS: &str = "id, book_key, book_id, start_block, start_offset, end_block, \
    end_offset, text, prefix, suffix, section_title, book_title, book_authors, anchor_lost, \
    note, created_at, updated_at, deleted_at, deleted_reason, profile_id, place_note";

fn block(n: i64) -> BlockId {
    BlockId::new(u32::try_from(n).unwrap_or(0)).unwrap_or(BlockId::UNASSIGNED)
}

fn annotation_row(row: &Row<'_>) -> rusqlite::Result<Annotation> {
    Ok(Annotation {
        id: row.get(0)?,
        book_key: row.get(1)?,
        book_id: row.get(2)?,
        anchor: Anchor {
            start_block: block(row.get(3)?),
            start_offset: row.get(4)?,
            end_block: block(row.get(5)?),
            end_offset: row.get(6)?,
        },
        quote: Quote {
            text: row.get(7)?,
            prefix: row.get(8)?,
            suffix: row.get(9)?,
        },
        section_title: row.get(10)?,
        book_title: row.get(11)?,
        book_authors: row.get(12)?,
        anchor_lost: row.get(13)?,
        note: row.get(14)?,
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
        deleted_at: row.get(17)?,
        deleted_reason: row
            .get::<_, Option<String>>(18)?
            .as_deref()
            .and_then(DeletedReason::parse),
        profile: row.get(19)?,
        place_note: row.get(20)?,
    })
}

/// A note as stored: blank notes are `NULL`.
fn stored_note(note: Option<&str>) -> Option<&str> {
    note.filter(|n| !n.trim().is_empty())
}

/// Stores a new annotation of `profile` with a fresh UUID and returns it.
pub fn insert(
    conn: &Connection,
    profile: ProfileId,
    new: &NewAnnotation,
    now: i64,
) -> Result<Annotation, StorageError> {
    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        &format!(
            "INSERT INTO annotations ({COLUMNS}) VALUES
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0, ?14, ?15, ?15,
              NULL, NULL, ?16, ?17)"
        ),
        params![
            id,
            new.book.key,
            new.book.id,
            new.anchor.start_block.ordinal(),
            new.anchor.start_offset,
            new.anchor.end_block.ordinal(),
            new.anchor.end_offset,
            new.quote.text,
            new.quote.prefix,
            new.quote.suffix,
            new.section_title,
            new.book.title,
            new.book.authors,
            stored_note(new.note.as_deref()),
            now,
            profile,
            new.place_note,
        ],
    )?;
    Ok(get(conn, profile, &id)?.expect("the row was just inserted"))
}

/// The annotation of `profile` with `id`, deleted or not.
pub fn get(
    conn: &Connection,
    profile: ProfileId,
    id: &str,
) -> Result<Option<Annotation>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM annotations WHERE id = ?1 AND profile_id = ?2"),
            params![id, profile],
            annotation_row,
        )
        .optional()?)
}

/// Replaces the note of a live annotation of `profile`; returns it, or `None` if
/// `profile` has no such live annotation. An annotation without quoted text becomes a
/// note on its place with a note that is not blank, and a bookmark without one.
///
/// The new `updated_at` is `now`, but always after the previous one: records merged
/// through the hub keep the newest `updated_at` (a tie goes by the record's bytes),
/// and it is in whole seconds, so a change made in the second the record was made or
/// synced must still be newer than the version before it. The hub reader does the
/// same (`changedAt` in `assets/hub/hub.js`).
pub fn set_note(
    conn: &Connection,
    profile: ProfileId,
    id: &str,
    note: Option<&str>,
    now: i64,
) -> Result<Option<Annotation>, StorageError> {
    let changed = conn.execute(
        "UPDATE annotations SET note = ?2, updated_at = max(?3, updated_at + 1),
                place_note = (text = '' AND ?2 IS NOT NULL)
         WHERE id = ?1 AND profile_id = ?4 AND deleted_at IS NULL",
        params![id, stored_note(note), now, profile],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    get(conn, profile, id)
}

/// Deletes a live annotation of `profile` (soft, reason [`DeletedReason::User`]);
/// returns it, or `None` if `profile` has no such live annotation. The new
/// `updated_at` is `now`, but always after the previous one, as in [`set_note`].
pub fn delete(
    conn: &Connection,
    profile: ProfileId,
    id: &str,
    now: i64,
) -> Result<Option<Annotation>, StorageError> {
    let changed = conn.execute(
        "UPDATE annotations SET deleted_at = ?2, deleted_reason = 'user',
                updated_at = max(?2, updated_at + 1)
         WHERE id = ?1 AND profile_id = ?3 AND deleted_at IS NULL",
        params![id, now, profile],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    get(conn, profile, id)
}

const BOOK_ORDER: &str = "start_block, start_offset, end_block, end_offset, created_at, id";

/// The live annotations of `profile` in a book, in book order.
pub fn for_book(
    conn: &Connection,
    profile: ProfileId,
    key: &[u8],
) -> Result<Vec<Annotation>, StorageError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM annotations
         WHERE profile_id = ?1 AND book_key = ?2 AND deleted_at IS NULL
         ORDER BY {BOOK_ORDER}"
    ))?;
    let rows = stmt.query_map(params![profile, key], annotation_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The live annotations of every profile in a book, in book order (re-attaching).
pub fn for_key(conn: &Connection, key: &[u8]) -> Result<Vec<Annotation>, StorageError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM annotations
         WHERE book_key = ?1 AND deleted_at IS NULL
         ORDER BY {BOOK_ORDER}"
    ))?;
    let rows = stmt.query_map([key], annotation_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The number of live bookmarks (with the notes on places) and quotes of `profile` in
/// a book.
pub fn counts(
    conn: &Connection,
    profile: ProfileId,
    key: &[u8],
) -> Result<(u64, u64), StorageError> {
    Ok(conn.query_row(
        "SELECT count(*) FILTER (WHERE text = ''), count(*) FILTER (WHERE text != '')
         FROM annotations WHERE profile_id = ?1 AND book_key = ?2 AND deleted_at IS NULL",
        params![profile, key],
        |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
    )?)
}

/// The number of live bookmarks (with the notes on places) and quotes of `profile` in
/// every book that has any: `(book key, bookmarks, quotes)`.
pub fn counts_by_book(
    conn: &Connection,
    profile: ProfileId,
) -> Result<Vec<(Vec<u8>, u64, u64)>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT book_key, count(*) FILTER (WHERE text = ''), count(*) FILTER (WHERE text != '')
         FROM annotations WHERE profile_id = ?1 AND deleted_at IS NULL GROUP BY book_key",
    )?;
    let rows = stmt.query_map([profile], |row| {
        Ok((
            row.get(0)?,
            row.get::<_, i64>(1)? as u64,
            row.get::<_, i64>(2)? as u64,
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Live marks (not bookmarks) of `profile`, most recently created first.
pub fn latest_marks(
    conn: &Connection,
    profile: ProfileId,
    limit: u32,
) -> Result<Vec<Annotation>, StorageError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM annotations
         WHERE profile_id = ?1 AND text != '' AND deleted_at IS NULL
         ORDER BY created_at DESC, id LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![profile, limit], annotation_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The live reading positions of `profile` in all books: `(book key, progress in per
/// mille, whether the book is marked finished)`.
pub fn progress_by_book(
    conn: &Connection,
    profile: ProfileId,
) -> Result<Vec<(Vec<u8>, u16, bool)>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT book_key, progress, finished_at IS NOT NULL FROM reading_positions
          WHERE profile_id = ?1 AND deleted_at IS NULL",
    )?;
    let rows = stmt.query_map([profile], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Moves an annotation (of any profile) to a new place (and book), after
/// re-attaching.
#[allow(clippy::too_many_arguments)]
pub fn reanchor(
    conn: &Connection,
    id: &str,
    book: &BookSnapshot,
    anchor: &Anchor,
    section_title: Option<&str>,
    lost: bool,
    now: i64,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE annotations SET book_key = ?2, book_id = ?3, start_block = ?4,
             start_offset = ?5, end_block = ?6, end_offset = ?7, section_title = ?8,
             anchor_lost = ?9, updated_at = ?10
         WHERE id = ?1",
        params![
            id,
            book.key,
            book.id,
            anchor.start_block.ordinal(),
            anchor.start_offset,
            anchor.end_block.ordinal(),
            anchor.end_offset,
            section_title,
            lost,
            now
        ],
    )?;
    Ok(())
}

/// The rows of one book (content key) across both tables and all profiles: what
/// re-attaching and the cleanup work on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// The content key.
    pub key: Vec<u8>,
    /// The most recent book id hint.
    pub book_id: i64,
    /// The most recent title snapshot.
    pub title: String,
    /// The most recent authors snapshot.
    pub authors: String,
    /// When the group was soft-deleted because its book was removed (all its rows are
    /// deleted then); `None` while it is live.
    pub removed_at: Option<i64>,
}

/// Every group with live rows or rows deleted because the book was removed (user
/// tombstones alone do not make a group), over all profiles.
pub fn groups(conn: &Connection) -> Result<Vec<Group>, StorageError> {
    let mut stmt = conn.prepare(
        "WITH rows AS (
             SELECT book_key, book_id, book_title, book_authors, updated_at, deleted_at
               FROM annotations
              WHERE deleted_reason IS NULL OR deleted_reason = 'book_removed'
             UNION ALL
             SELECT book_key, book_id, book_title, book_authors, updated_at, deleted_at
               FROM reading_positions
         ),
         ranked AS (
             SELECT *,
                    row_number() OVER (PARTITION BY book_key ORDER BY updated_at DESC) AS n,
                    count(*) FILTER (WHERE deleted_at IS NULL)
                        OVER (PARTITION BY book_key) AS live,
                    max(deleted_at) OVER (PARTITION BY book_key) AS removed_at
               FROM rows
         )
         SELECT book_key, book_id, book_title, book_authors,
                CASE WHEN live = 0 THEN removed_at END
           FROM ranked WHERE n = 1 ORDER BY book_key",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(Group {
            key: row.get(0)?,
            book_id: row.get(1)?,
            title: row.get(2)?,
            authors: row.get(3)?,
            removed_at: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Soft-deletes the live rows of a group (all profiles) because its book was removed.
pub fn remove_group(conn: &Connection, key: &[u8], now: i64) -> Result<(), StorageError> {
    for table in ["annotations", "reading_positions"] {
        conn.execute(
            &format!(
                "UPDATE {table} SET deleted_at = ?2, deleted_reason = 'book_removed'
                 WHERE book_key = ?1 AND deleted_at IS NULL"
            ),
            params![key, now],
        )?;
    }
    Ok(())
}

/// Restores the rows of a group (all profiles) deleted because its book was removed.
pub fn restore_group(conn: &Connection, key: &[u8]) -> Result<(), StorageError> {
    for table in ["annotations", "reading_positions"] {
        conn.execute(
            &format!(
                "UPDATE {table} SET deleted_at = NULL, deleted_reason = NULL
                 WHERE book_key = ?1 AND deleted_reason = 'book_removed'"
            ),
            [key],
        )?;
    }
    Ok(())
}

/// Deletes for good the rows (of all profiles) deleted because their book was
/// removed, at or before `cutoff`; returns how many. User tombstones are never purged.
pub fn purge_removed(conn: &Connection, cutoff: i64) -> Result<u64, StorageError> {
    let mut purged = 0;
    for table in ["annotations", "reading_positions"] {
        purged += conn.execute(
            &format!(
                "DELETE FROM {table}
                 WHERE deleted_reason = 'book_removed' AND deleted_at <= ?1"
            ),
            [cutoff],
        )? as u64;
    }
    Ok(purged)
}

/// The reading position in a book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadingPosition {
    /// The book (content key and snapshot).
    pub book: BookSnapshot,
    /// The topmost visible block.
    pub block: BlockId,
    /// Where the top line of the screen starts in [`block`](Self::block), in code
    /// points of its rendered text (0 = the start of the block).
    pub offset: u32,
    /// The start of the block (fingerprint for re-attaching).
    pub suffix: String,
    /// Progress through the main text in per mille (1000 = the end of the main text).
    pub progress: u16,
    /// When it was saved (Unix seconds).
    pub updated_at: i64,
    /// When the book was marked finished (Unix seconds), `None` if it is not.
    ///
    /// Read from the database; [`save_position`] never writes it (see
    /// [`set_finished`]).
    pub finished_at: Option<i64>,
}

/// Saves a reading position of `profile`; a save always replaces the stored position.
///
/// Its `updated_at` is `position.updated_at`, but always after the stored row's, so a
/// position read here wins over every position this library has already seen, even one
/// from a device whose clock runs ahead (the newest `updated_at` wins the sync merge).
/// A saved position puts the book back on the profile's "Currently reading" list
/// unless it is marked finished: the finished mark is kept (reading a finished book
/// does not unmark it), and a new row starts unfinished.
pub fn save_position(
    conn: &Connection,
    profile: ProfileId,
    position: &ReadingPosition,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO reading_positions
             (profile_id, book_key, book_id, block, offset, suffix, progress, book_title,
              book_authors, updated_at)
         VALUES (?9, ?1, ?2, ?3, ?10, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (profile_id, book_key) DO UPDATE SET
             book_id = excluded.book_id, block = excluded.block, offset = excluded.offset,
             suffix = excluded.suffix, progress = excluded.progress,
             book_title = excluded.book_title, book_authors = excluded.book_authors,
             updated_at = max(excluded.updated_at, reading_positions.updated_at + 1),
             deleted_at = NULL, deleted_reason = NULL, dismissed_at = NULL",
        params![
            position.book.key,
            position.book.id,
            position.block.ordinal(),
            position.suffix,
            position.progress,
            position.book.title,
            position.book.authors,
            position.updated_at,
            profile,
            position.offset,
        ],
    )?;
    Ok(())
}

const POSITION_COLUMNS: &str = "book_key, book_id, book_title, book_authors, block, suffix, \
    progress, updated_at, finished_at, offset";

/// The live reading position of `profile` in a book.
pub fn position(
    conn: &Connection,
    profile: ProfileId,
    key: &[u8],
) -> Result<Option<ReadingPosition>, StorageError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {POSITION_COLUMNS} FROM reading_positions
                  WHERE profile_id = ?1 AND book_key = ?2 AND deleted_at IS NULL"
            ),
            params![profile, key],
            position_row,
        )
        .optional()?)
}

/// The live reading positions of every profile in a book (re-attaching).
pub fn positions_for_key(
    conn: &Connection,
    key: &[u8],
) -> Result<Vec<(ProfileId, ReadingPosition)>, StorageError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {POSITION_COLUMNS}, profile_id FROM reading_positions
          WHERE book_key = ?1 AND deleted_at IS NULL ORDER BY profile_id"
    ))?;
    let rows = stmt.query_map([key], |row| Ok((row.get(10)?, position_row(row)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn position_row(row: &Row<'_>) -> rusqlite::Result<ReadingPosition> {
    Ok(ReadingPosition {
        book: BookSnapshot {
            key: row.get(0)?,
            id: row.get(1)?,
            title: row.get(2)?,
            authors: row.get(3)?,
        },
        block: block(row.get(4)?),
        // A negative or oversized value (a damaged record) reads as the block's start.
        offset: row
            .get::<_, i64>(9)
            .map(|o| u32::try_from(o).unwrap_or(0))?,
        suffix: row.get(5)?,
        progress: row.get(6)?,
        updated_at: row.get(7)?,
        finished_at: row.get(8)?,
    })
}

/// Moves the reading position of `profile` in a group to another book (re-attaching),
/// unless that book has a newer one.
pub fn move_position(
    conn: &Connection,
    profile: ProfileId,
    from: &[u8],
    to: &BookSnapshot,
    block: BlockId,
    progress: u16,
) -> Result<(), StorageError> {
    let Some(old) = position(conn, profile, from)? else {
        return Ok(());
    };
    let dismissed: Option<i64> = conn.query_row(
        "SELECT dismissed_at FROM reading_positions WHERE profile_id = ?1 AND book_key = ?2",
        params![profile, from],
        |row| row.get(0),
    )?;
    conn.execute(
        "DELETE FROM reading_positions WHERE profile_id = ?1 AND book_key = ?2",
        params![profile, from],
    )?;
    save_position(
        conn,
        profile,
        &ReadingPosition {
            book: to.clone(),
            block,
            // The block may differ in the new version: its start.
            offset: 0,
            suffix: old.suffix,
            progress,
            updated_at: old.updated_at,
            finished_at: None,
        },
    )?;
    // Moving is not reading: a dismissed book stays off the list, a finished one
    // stays finished.
    conn.execute(
        "UPDATE reading_positions SET dismissed_at = ?3, finished_at = ?4
          WHERE profile_id = ?1 AND book_key = ?2",
        params![profile, to.key, dismissed, old.finished_at],
    )?;
    Ok(())
}

/// The "Currently reading" list of `profile`: live positions of books not marked
/// finished (whatever their progress) and not dismissed from the list, most recently
/// read first.
pub fn reading_list(
    conn: &Connection,
    profile: ProfileId,
) -> Result<Vec<ReadingPosition>, StorageError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {POSITION_COLUMNS} FROM reading_positions
          WHERE profile_id = ?1 AND deleted_at IS NULL AND dismissed_at IS NULL
            AND finished_at IS NULL
          ORDER BY updated_at DESC, book_key"
    ))?;
    let rows = stmt.query_map([profile], position_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What the other profiles are reading, for "Family is reading": the "Currently
/// reading" lists of the profiles that share their activity, except `profile`'s own;
/// most recently read first. Never annotations.
pub fn shared_reading(
    conn: &Connection,
    profile: ProfileId,
) -> Result<Vec<(ProfileId, ReadingPosition)>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT r.book_key, r.book_id, r.book_title, r.book_authors, r.block, r.suffix,
                r.progress, r.updated_at, r.finished_at, r.offset, r.profile_id
           FROM reading_positions r JOIN profiles p ON p.id = r.profile_id
          WHERE p.share_activity = 1 AND r.profile_id != ?1 AND r.deleted_at IS NULL
            AND r.dismissed_at IS NULL AND r.finished_at IS NULL
          ORDER BY r.updated_at DESC, r.profile_id, r.book_key",
    )?;
    let rows = stmt.query_map([profile], |row| Ok((row.get(10)?, position_row(row)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Removes every book from the "Currently reading" list of `profile`; the positions
/// are kept.
pub fn dismiss_all(conn: &Connection, profile: ProfileId, now: i64) -> Result<u64, StorageError> {
    Ok(conn.execute(
        "UPDATE reading_positions SET dismissed_at = ?1
          WHERE profile_id = ?2 AND dismissed_at IS NULL AND deleted_at IS NULL",
        params![now, profile],
    )? as u64)
}

/// Marks a book as finished for `profile` (`finished`), which takes it off the
/// "Currently reading" list, or unmarks it; the position and the progress are kept.
/// Bumps `updated_at` to `now`, so the change wins over older saves and reaches the
/// hub. Returns whether the book had a position (only a book with one can be marked).
///
/// # Examples
///
/// ```
/// use shelfgauge::annotations::store::{UserData, set_finished};
/// use shelfgauge::profiles::ProfileId;
///
/// let data = UserData::open_in_memory().unwrap();
/// // A book never opened has no position and cannot be marked.
/// assert!(!set_finished(&data.lock(), ProfileId::FIRST, b"key", true, 10).unwrap());
/// ```
pub fn set_finished(
    conn: &Connection,
    profile: ProfileId,
    key: &[u8],
    finished: bool,
    now: i64,
) -> Result<bool, StorageError> {
    let finished_at = finished.then_some(now);
    Ok(conn.execute(
        "UPDATE reading_positions SET finished_at = ?2, updated_at = max(?3, updated_at + 1)
          WHERE profile_id = ?4 AND book_key = ?1 AND deleted_at IS NULL",
        params![key, finished_at, now, profile],
    )? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: ProfileId = ProfileId::FIRST;

    fn b(n: u32) -> BlockId {
        BlockId::new(n).unwrap()
    }

    fn snapshot(key: &[u8]) -> BookSnapshot {
        BookSnapshot {
            key: key.to_vec(),
            id: 7,
            title: "Title".into(),
            authors: "Author".into(),
        }
    }

    fn new(key: &[u8], block: u32, text: &str) -> NewAnnotation {
        NewAnnotation {
            book: snapshot(key),
            anchor: Anchor {
                start_block: b(block),
                start_offset: 1,
                end_block: b(block),
                end_offset: 1 + text.chars().count() as u32,
            },
            quote: Quote {
                text: text.into(),
                prefix: "p".into(),
                suffix: "s".into(),
            },
            section_title: Some("Chapter".into()),
            note: None,
            place_note: false,
        }
    }

    #[test]
    fn round_trip_and_book_order() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let later = insert(&conn, P, &new(b"k", 9, "later"), 10).unwrap();
        let first = insert(&conn, P, &new(b"k", 2, "first"), 11).unwrap();
        let mark = insert(&conn, P, &new(b"k", 5, ""), 12).unwrap();
        insert(&conn, P, &new(b"other", 1, "x"), 12).unwrap();
        assert_eq!(later.id.len(), 36, "a UUID");
        assert_ne!(later.id, first.id);
        let list = for_book(&conn, P, b"k").unwrap();
        let ids: Vec<&str> = list.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, [&first.id, &mark.id, &later.id]);
        assert_eq!(list[0], first);
        assert_eq!(first.quote.text, "first");
        assert_eq!(first.section_title.as_deref(), Some("Chapter"));
        assert_eq!(first.created_at, 11);
        assert_eq!(counts(&conn, P, b"k").unwrap(), (1, 2));
    }

    #[test]
    fn notes_and_soft_delete() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let a = insert(&conn, P, &new(b"k", 2, "text"), 1).unwrap();
        let edited = set_note(&conn, P, &a.id, Some("my note"), 5)
            .unwrap()
            .unwrap();
        assert_eq!(edited.note.as_deref(), Some("my note"));
        assert_eq!(edited.updated_at, 5);
        assert_eq!(edited.quote, a.quote, "the text is immutable");
        let cleared = set_note(&conn, P, &a.id, Some("  "), 6).unwrap().unwrap();
        assert_eq!(cleared.note, None);
        let deleted = delete(&conn, P, &a.id, 7).unwrap().unwrap();
        assert_eq!(deleted.deleted_reason, Some(DeletedReason::User));
        assert!(for_book(&conn, P, b"k").unwrap().is_empty());
        assert_eq!(counts(&conn, P, b"k").unwrap(), (0, 0));
        assert!(delete(&conn, P, &a.id, 8).unwrap().is_none());
        assert!(set_note(&conn, P, &a.id, Some("x"), 8).unwrap().is_none());
        assert!(
            set_note(&conn, P, "missing", Some("x"), 8)
                .unwrap()
                .is_none()
        );
        // The tombstone is kept.
        assert!(get(&conn, P, &a.id).unwrap().unwrap().deleted_at.is_some());
    }

    #[test]
    fn groups_removal_restore_and_purge() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let a = insert(&conn, P, &new(b"gone", 2, "a"), 1).unwrap();
        let tomb = insert(&conn, P, &new(b"gone", 3, "b"), 1).unwrap();
        delete(&conn, P, &tomb.id, 2).unwrap();
        insert(&conn, P, &new(b"live", 2, "c"), 1).unwrap();
        let only_tombstones = insert(&conn, P, &new(b"tomb", 2, "d"), 1).unwrap();
        delete(&conn, P, &only_tombstones.id, 2).unwrap();
        let keys = |conn: &Connection| -> Vec<(Vec<u8>, Option<i64>)> {
            groups(conn)
                .unwrap()
                .into_iter()
                .map(|g| (g.key, g.removed_at))
                .collect()
        };
        assert_eq!(
            keys(&conn),
            [(b"gone".to_vec(), None), (b"live".to_vec(), None)]
        );

        remove_group(&conn, b"gone", 100).unwrap();
        assert!(for_book(&conn, P, b"gone").unwrap().is_empty());
        assert_eq!(keys(&conn)[0], (b"gone".to_vec(), Some(100)));
        restore_group(&conn, b"gone").unwrap();
        assert_eq!(for_book(&conn, P, b"gone").unwrap()[0].id, a.id);
        assert!(
            get(&conn, P, &tomb.id)
                .unwrap()
                .unwrap()
                .deleted_at
                .is_some(),
            "user tombstones stay deleted"
        );

        remove_group(&conn, b"gone", 100).unwrap();
        assert_eq!(purge_removed(&conn, 99).unwrap(), 0);
        assert_eq!(purge_removed(&conn, 100).unwrap(), 1);
        assert!(get(&conn, P, &a.id).unwrap().is_none());
        assert!(get(&conn, P, &tomb.id).unwrap().is_some(), "never purged");
        assert_eq!(keys(&conn), [(b"live".to_vec(), None)]);
    }

    fn position_at(key: &[u8], block: u32, at: i64) -> ReadingPosition {
        ReadingPosition {
            book: snapshot(key),
            block: b(block),
            offset: 0,
            suffix: "start".into(),
            progress: 250,
            updated_at: at,
            finished_at: None,
        }
    }

    #[test]
    fn positions_last_write_wins() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        assert_eq!(position(&conn, P, b"k").unwrap(), None);
        save_position(&conn, P, &position_at(b"k", 5, 10)).unwrap();
        save_position(&conn, P, &position_at(b"k", 9, 20)).unwrap();
        assert_eq!(position(&conn, P, b"k").unwrap().unwrap().block, b(9));
        // A clock behind the stored position (one pulled from a device whose clock
        // runs ahead): the save still wins, just after it.
        save_position(&conn, P, &position_at(b"k", 3, 15)).unwrap();
        let behind = position(&conn, P, b"k").unwrap().unwrap();
        assert_eq!((behind.block, behind.updated_at), (b(3), 21));
        // The same second: after it again.
        save_position(&conn, P, &position_at(b"k", 4, 21)).unwrap();
        let same = position(&conn, P, b"k").unwrap().unwrap();
        assert_eq!((same.block, same.updated_at), (b(4), 22));
        save_position(&conn, P, &position_at(b"k", 4, 40)).unwrap();
        assert_eq!(position(&conn, P, b"k").unwrap().unwrap().updated_at, 40);

        // Positions form groups and follow removal and restore.
        assert_eq!(groups(&conn).unwrap().len(), 1);
        remove_group(&conn, b"k", 50).unwrap();
        assert_eq!(position(&conn, P, b"k").unwrap(), None);
        restore_group(&conn, b"k").unwrap();
        assert!(position(&conn, P, b"k").unwrap().is_some());

        let to = snapshot(b"new");
        move_position(&conn, P, b"k", &to, b(6), 300).unwrap();
        assert_eq!(position(&conn, P, b"k").unwrap(), None);
        let moved = position(&conn, P, b"new").unwrap().unwrap();
        assert_eq!(
            (moved.block, moved.progress, moved.updated_at),
            (b(6), 300, 40)
        );
    }

    #[test]
    fn positions_keep_the_offset() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let mut at = position_at(b"k", 5, 10);
        at.offset = 1234;
        save_position(&conn, P, &at).unwrap();
        assert_eq!(position(&conn, P, b"k").unwrap().unwrap().offset, 1234);
        // A later save in another block replaces it.
        let mut later = position_at(b"k", 6, 20);
        later.offset = 7;
        save_position(&conn, P, &later).unwrap();
        let read = position(&conn, P, b"k").unwrap().unwrap();
        assert_eq!((read.block, read.offset), (b(6), 7));
        assert_eq!(positions_for_key(&conn, b"k").unwrap()[0].1.offset, 7);
        // Moving to another version of the book starts the block over.
        move_position(&conn, P, b"k", &snapshot(b"new"), b(6), 300).unwrap();
        assert_eq!(position(&conn, P, b"new").unwrap().unwrap().offset, 0);
    }

    #[test]
    fn reading_list_dismiss_and_finish() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        save_position(&conn, P, &position_at(b"a", 5, 10)).unwrap();
        save_position(&conn, P, &position_at(b"b", 5, 30)).unwrap();
        save_position(&conn, P, &position_at(b"c", 5, 20)).unwrap();
        let keys = |conn: &Connection| -> Vec<Vec<u8>> {
            reading_list(conn, P)
                .unwrap()
                .into_iter()
                .map(|p| p.book.key)
                .collect()
        };
        assert_eq!(keys(&conn), [b"b".to_vec(), b"c".to_vec(), b"a".to_vec()]);

        assert!(set_finished(&conn, P, b"c", true, 40).unwrap());
        assert!(!set_finished(&conn, P, b"x", true, 40).unwrap());
        let c = position(&conn, P, b"c").unwrap().unwrap();
        assert_eq!(
            (c.progress, c.finished_at, c.updated_at),
            (250, Some(40), 40),
            "the mark keeps the progress"
        );
        assert_eq!(keys(&conn), [b"b".to_vec(), b"a".to_vec()]);
        assert_eq!(
            progress_by_book(&conn, P)
                .unwrap()
                .iter()
                .filter(|p| p.2)
                .count(),
            1
        );

        assert_eq!(dismiss_all(&conn, P, 50).unwrap(), 3);
        assert!(keys(&conn).is_empty());
        assert!(
            position(&conn, P, b"a").unwrap().is_some(),
            "positions are kept"
        );
        // Reading again puts a book back.
        save_position(&conn, P, &position_at(b"a", 6, 60)).unwrap();
        assert_eq!(keys(&conn), [b"a".to_vec()]);
        // Re-attaching is not reading: a dismissed book stays off the list.
        move_position(&conn, P, b"b", &snapshot(b"moved"), b(2), 100).unwrap();
        assert_eq!(keys(&conn), [b"a".to_vec()]);
        // A deleted (removed book) position is not listed.
        remove_group(&conn, b"a", 70).unwrap();
        assert!(keys(&conn).is_empty());
    }

    #[test]
    fn finished_mark_toggles_and_survives_reading() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let listed = |conn: &Connection| reading_list(conn, P).unwrap().len();
        save_position(&conn, P, &position_at(b"k", 5, 10)).unwrap();
        assert!(set_finished(&conn, P, b"k", true, 20).unwrap());
        assert_eq!(listed(&conn), 0);
        // A clock behind the position: the mark still changes after it.
        assert!(set_finished(&conn, P, b"k", false, 15).unwrap());
        let behind = position(&conn, P, b"k").unwrap().unwrap();
        assert_eq!((behind.finished_at, behind.updated_at), (None, 21));
        assert!(set_finished(&conn, P, b"k", true, 20).unwrap());
        assert_eq!(position(&conn, P, b"k").unwrap().unwrap().updated_at, 22);

        // Reading on keeps the mark and only moves the position.
        save_position(&conn, P, &position_at(b"k", 8, 30)).unwrap();
        let read_on = position(&conn, P, b"k").unwrap().unwrap();
        assert_eq!((read_on.block, read_on.finished_at), (b(8), Some(20)));
        assert_eq!(listed(&conn), 0);

        // Re-attaching keeps it too.
        move_position(&conn, P, b"k", &snapshot(b"m"), b(3), 400).unwrap();
        assert_eq!(
            position(&conn, P, b"m").unwrap().unwrap().finished_at,
            Some(20)
        );

        // Unmarking puts the book back, with its progress.
        assert!(set_finished(&conn, P, b"m", false, 40).unwrap());
        let back = position(&conn, P, b"m").unwrap().unwrap();
        assert_eq!(
            (back.finished_at, back.progress, back.updated_at),
            (None, 400, 40)
        );
        assert_eq!(listed(&conn), 1);

        // A book read to the end without the mark stays on the list.
        let mut end = position_at(b"e", 9, 50);
        end.progress = 1000;
        save_position(&conn, P, &end).unwrap();
        assert_eq!(listed(&conn), 2);
    }

    #[test]
    fn place_notes_count_with_the_bookmarks() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        insert(&conn, P, &new(b"k", 1, ""), 1).unwrap();
        insert(&conn, P, &new(b"k", 2, "quote"), 2).unwrap();
        let mut place = new(b"k", 3, "");
        place.place_note = true;
        place.note = Some("A thought".into());
        let note = insert(&conn, P, &place, 3).unwrap();
        assert!(note.place_note && !note.is_bookmark());
        assert_eq!(note.note.as_deref(), Some("A thought"));
        assert_eq!(get(&conn, P, &note.id).unwrap().unwrap(), note);
        assert_eq!(counts(&conn, P, b"k").unwrap(), (2, 1));
        assert_eq!(counts_by_book(&conn, P).unwrap(), [(b"k".to_vec(), 2, 1)]);
        let latest = latest_marks(&conn, P, 10).unwrap();
        assert_eq!(latest.len(), 1, "the latest quotes have text");
    }

    #[test]
    fn a_change_in_the_same_second_is_still_newer() {
        // The newest `updated_at` wins a merge through the hub; a change made in the
        // second the record was made (or synced) must not tie with its old version.
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let quote = insert(&conn, P, &new(b"k", 1, "quote"), 100).unwrap();
        assert_eq!(quote.updated_at, 100);
        let first = set_note(&conn, P, &quote.id, Some("a"), 100)
            .unwrap()
            .unwrap();
        assert_eq!(first.updated_at, 101, "the same second: one later");
        let second = set_note(&conn, P, &quote.id, Some("b"), 100)
            .unwrap()
            .unwrap();
        assert_eq!(second.updated_at, 102, "and again");
        let later = set_note(&conn, P, &quote.id, Some("c"), 200)
            .unwrap()
            .unwrap();
        assert_eq!(later.updated_at, 200, "later: the time itself");
        let deleted = delete(&conn, P, &quote.id, 200).unwrap().unwrap();
        assert_eq!(
            (deleted.updated_at, deleted.deleted_at),
            (201, Some(200)),
            "a deletion too"
        );
    }

    #[test]
    fn a_note_makes_a_bookmark_a_place_note_and_back() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let bookmark = insert(&conn, P, &new(b"k", 1, ""), 1).unwrap();
        assert!(bookmark.is_bookmark());

        let noted = set_note(&conn, P, &bookmark.id, Some("A thought"), 5)
            .unwrap()
            .unwrap();
        assert!(noted.place_note && !noted.is_bookmark(), "edited: a note");
        assert_eq!(
            (noted.note.as_deref(), noted.updated_at, noted.created_at),
            (Some("A thought"), 5, 1),
            "the same record, made at the same time"
        );

        let edited = set_note(&conn, P, &bookmark.id, Some("Another"), 6)
            .unwrap()
            .unwrap();
        assert!(edited.place_note);

        for blank in [Some("  \n"), None] {
            set_note(&conn, P, &bookmark.id, Some("Again"), 7).unwrap();
            let back = set_note(&conn, P, &bookmark.id, blank, 8).unwrap().unwrap();
            assert!(
                back.is_bookmark() && !back.place_note && back.note.is_none(),
                "emptied: a bookmark again ({blank:?})"
            );
        }

        // A quote's note never makes it a note on a place.
        let quote = insert(&conn, P, &new(b"k", 2, "quote"), 2).unwrap();
        let quote = set_note(&conn, P, &quote.id, Some("Mine"), 9)
            .unwrap()
            .unwrap();
        assert!(!quote.place_note && !quote.is_bookmark());
    }

    #[test]
    fn version_26_makes_the_owner_a_person_with_this_computer_as_their_device() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..25]).unwrap();
        conn.execute_batch(
            "INSERT INTO profiles (id, name, role, created_at) VALUES (2, 'Anna', 'reader', 0);
             INSERT INTO hub_accounts (profile_id, role, account_key, created_at,
                                       personal_key, personal_key_id)
               VALUES (1, 'owner', x'01', 0, x'02', 1), (2, 'reader', x'03', 0, NULL, NULL);",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let rows: Vec<(i64, bool, bool, Option<Vec<u8>>)> = conn
            .prepare(
                "SELECT profile_id, on_this_computer, hub_owner, personal_key
                   FROM hub_accounts ORDER BY profile_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            [(1, true, true, Some(vec![2])), (2, false, false, None)]
        );
        // The outbox triggers follow the choice, not a role.
        let triggers: Vec<String> = conn
            .prepare(
                "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'hub_outbox_%'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(triggers.len(), 4);
        assert!(
            triggers.iter().all(|t| t.contains("on_this_computer")),
            "{triggers:?}"
        );
        // The first profile's export files move into its folder once.
        let moves: i64 = conn
            .query_row("SELECT count(*) FROM export_moves", [], |r| r.get(0))
            .unwrap();
        assert_eq!(moves, 1);
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('hub_accounts')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!columns.contains(&"role".to_owned()));
    }

    #[test]
    fn version_17_seals_the_catalog_again_and_keeps_its_generation() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..16]).unwrap();
        conn.execute_batch(
            "INSERT INTO hub_catalog (id, catalog_key, key_id, generation, chunk_count, index_hash)
             VALUES (1, x'01', 1, 42, 2, x'aa');
             INSERT INTO hub_catalog_chunks (number, sha256) VALUES (0, x'bb'), (1, x'cc');
             INSERT INTO hub_catalog_covers (cover_id, uploaded_at) VALUES (x'dd', 1);",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(
            (count("hub_catalog_chunks"), count("hub_catalog_covers")),
            (0, 0)
        );
        let (generation, hash): (i64, Option<Vec<u8>>) = conn
            .query_row("SELECT generation, index_hash FROM hub_catalog", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((generation, hash), (42, None));
        assert_eq!(count("hub_presence"), 0);
    }

    #[test]
    fn version_14_queues_the_shelf_again_and_the_owners_marks_only() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..13]).unwrap();
        conn.execute_batch(
            "INSERT INTO profiles (id, name, role, created_at) VALUES (2, 'Anna', 'reader', 0);
             INSERT INTO hub_library (id, hub_url, library_id, handle, token, created_at)
             VALUES (1, 'https://hub.example.org', x'00', 'smiths', 't', 1);
             INSERT INTO hub_accounts (profile_id, role, account_key, created_at)
             VALUES (1, 'owner', x'01', 1), (2, 'reader', x'02', 1);
             INSERT INTO hub_shelf (profile_id, book_key, state, instance, title, authors, updated_at)
             VALUES (1, x'aa', 'published', 'Home', 'T', 'A', 1),
                    (1, x'bb', 'removing', 'Home', 'T', 'A', 1),
                    (2, x'aa', 'published', 'Home', 'T', 'A', 1);
             INSERT INTO annotations (id, profile_id, book_key, book_id, start_block,
                 start_offset, end_block, end_offset, text, prefix, suffix, book_title,
                 book_authors, created_at, updated_at)
             VALUES ('owners', 1, x'aa', 1, 3, 0, 3, 0, 'q', '', 's', 'T', 'A', 1, 1),
                    ('annas', 2, x'aa', 1, 3, 0, 3, 0, 'q', '', 's', 'T', 'A', 1, 1),
                    ('off-shelf', 1, x'bb', 1, 3, 0, 3, 0, 'q', '', 's', 'T', 'A', 1, 1);
             INSERT INTO reading_positions (profile_id, book_key, book_id, block, suffix,
                 progress, book_title, book_authors, updated_at)
             VALUES (1, x'aa', 1, 3, '', 10, 'T', 'A', 1), (2, x'aa', 1, 3, '', 10, 'T', 'A', 1);
             DELETE FROM hub_outbox;",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let queued: Vec<(i64, String, String)> = conn
            .prepare("SELECT profile_id, kind, quote(key) FROM hub_outbox ORDER BY 1, 2, 3")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let row = |p: i64, kind: &str, key: &str| (p, kind.to_owned(), key.to_owned());
        assert_eq!(
            queued,
            [
                row(1, "annotation", "'owners'"),
                row(1, "position", "X'AA'"),
                row(1, "shelf_item", "X'AA'"),
                row(2, "shelf_item", "X'AA'"),
            ]
        );
    }

    #[test]
    fn version_11_forgets_the_v2_hub_and_keeps_the_marks() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..11]).unwrap();
        conn.execute_batch(
            "INSERT INTO hub_library (id, hub_url, library_id, handle, token, created_at)
             VALUES (1, 'https://hub.example.org', x'00', 'smiths', 't', 1);
             INSERT INTO showcase_folders (kind, path, marked_at) VALUES ('dir', 'fiction', 1);
             INSERT INTO annotations (id, profile_id, book_key, book_id, start_block,
                 start_offset, end_block, end_offset, text, prefix, suffix, book_title,
                 book_authors, note, created_at, updated_at)
             VALUES ('a', 1, x'01', 1, 3, 0, 3, 0, 'q', '', 's', 'T', 'A', 'kept', 1, 1);",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("hub_library"), 0, "the V2 hub is forgotten");
        assert_eq!(count("showcase_folders"), 1, "the Showcase's folders stay");
        assert_eq!(
            get(&conn, P, "a").unwrap().unwrap().note.as_deref(),
            Some("kept")
        );
        let legacy: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name = 'hub_legacy_accounts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(legacy, 0);
    }

    #[test]
    fn version_10_annotations_are_not_place_notes() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..10]).unwrap();
        conn.execute_batch(
            "INSERT INTO annotations (id, profile_id, book_key, book_id, start_block,
                 start_offset, end_block, end_offset, text, prefix, suffix, book_title,
                 book_authors, note, created_at, updated_at)
             VALUES ('a', 1, x'01', 1, 3, 0, 3, 0, '', '', 's', 'T', 'A', 'named', 1, 1);",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let old = get(&conn, P, "a").unwrap().unwrap();
        assert!(
            !old.place_note && old.is_bookmark(),
            "a named bookmark stays one"
        );
    }

    #[test]
    fn version_8_finished_positions_get_the_mark() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..8]).unwrap();
        conn.execute_batch(
            "INSERT INTO reading_positions (profile_id, book_key, book_id, block, suffix,
                 progress, book_title, book_authors, updated_at)
             VALUES (1, x'01', 1, 3, 's', 1000, 'T', 'A', 5),
                    (1, x'02', 2, 3, 's', 420, 'T2', 'A2', 6);
             INSERT INTO reading_positions (profile_id, book_key, book_id, block, suffix,
                 progress, book_title, book_authors, updated_at, deleted_at)
             VALUES (1, x'03', 3, 3, 's', 1000, 'T3', 'A3', 7, 8);",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let finished = position(&conn, P, b"\x01").unwrap().unwrap();
        assert_eq!((finished.progress, finished.finished_at), (1000, Some(5)));
        let reading = position(&conn, P, b"\x02").unwrap().unwrap();
        assert_eq!(reading.finished_at, None);
        let deleted: Option<i64> = conn
            .query_row(
                "SELECT finished_at FROM reading_positions WHERE book_key = x'03'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(deleted, None, "a deleted position is left alone");
        let keys: Vec<Vec<u8>> = reading_list(&conn, P)
            .unwrap()
            .into_iter()
            .map(|p| p.book.key)
            .collect();
        assert_eq!(keys, [b"\x02".to_vec()]);
    }

    #[test]
    fn version_1_positions_get_dismissed_at() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..1]).unwrap();
        conn.execute(
            "INSERT INTO reading_positions (book_key, book_id, block, suffix, progress,
                 book_title, book_authors, updated_at)
             VALUES (x'01', 1, 3, 's', 10, 'T', 'A', 5)",
            [],
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        assert_eq!(reading_list(&conn, P).unwrap().len(), 1);
    }

    #[test]
    fn version_2_rows_move_to_the_owner_profile() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..2]).unwrap();
        conn.execute_batch(
            "INSERT INTO annotations (id, book_key, book_id, start_block, start_offset,
                 end_block, end_offset, text, prefix, suffix, section_title, book_title,
                 book_authors, note, created_at, updated_at)
             VALUES ('a1', x'01', 1, 3, 0, 3, 4, 'text', 'p', 's', 'Ch', 'T', 'A', 'n', 5, 6);
             INSERT INTO annotations (id, book_key, book_id, start_block, start_offset,
                 end_block, end_offset, text, prefix, suffix, book_title, book_authors,
                 created_at, updated_at, deleted_at, deleted_reason)
             VALUES ('a2', x'02', 2, 1, 0, 1, 0, '', '', 's', 'T2', 'A2', 1, 2, 3, 'user');
             INSERT INTO reading_positions (book_key, book_id, block, suffix, progress,
                 book_title, book_authors, updated_at, dismissed_at)
             VALUES (x'01', 1, 3, 's', 10, 'T', 'A', 5, 7);
             INSERT INTO reading_positions (book_key, book_id, block, suffix, progress,
                 book_title, book_authors, updated_at)
             VALUES (x'02', 2, 4, 's', 20, 'T2', 'A2', 9);",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();

        let a = get(&conn, P, "a1").unwrap().unwrap();
        assert_eq!(a.profile, P);
        assert_eq!(
            (a.note.as_deref(), a.created_at, a.updated_at),
            (Some("n"), 5, 6)
        );
        let tomb = get(&conn, P, "a2").unwrap().unwrap();
        assert_eq!(tomb.deleted_reason, Some(DeletedReason::User));
        // The dismissed position stays dismissed; the other one is on the list.
        let list = reading_list(&conn, P).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].book.key, vec![2]);
        assert_eq!(position(&conn, P, &[1]).unwrap().unwrap().progress, 10);
        let profile_ids: Vec<i64> = conn
            .prepare("SELECT profile_id FROM reading_positions")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(profile_ids, [1, 1]);
        let violations: i64 = conn
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(violations, 0);
        // Positions are keyed by profile: another profile has its own on the same key.
        conn.execute(
            "INSERT INTO profiles (id, name, role, created_at) VALUES (2, 'Anna', 'reader', 0)",
            [],
        )
        .unwrap();
        let anna = ProfileId(2);
        save_position(&conn, anna, &position_at(&[1], 8, 100)).unwrap();
        assert_eq!(position(&conn, P, &[1]).unwrap().unwrap().block, b(3));
        assert_eq!(position(&conn, anna, &[1]).unwrap().unwrap().block, b(8));
    }

    #[test]
    fn profiles_are_kept_apart() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let anna =
            crate::profiles::store::create(&conn, "Anna", 1, crate::profiles::Role::Reader, 0)
                .unwrap()
                .id;
        let mine = insert(&conn, P, &new(b"k", 2, "mine"), 1).unwrap();
        let hers = insert(&conn, anna, &new(b"k", 3, "hers"), 2).unwrap();
        assert_eq!(
            for_book(&conn, P, b"k").unwrap(),
            std::slice::from_ref(&mine)
        );
        assert_eq!(
            for_book(&conn, anna, b"k").unwrap(),
            std::slice::from_ref(&hers)
        );
        assert_eq!(for_key(&conn, b"k").unwrap().len(), 2);
        assert_eq!(counts(&conn, anna, b"k").unwrap(), (0, 1));
        assert_eq!(
            latest_marks(&conn, P, 10).unwrap(),
            std::slice::from_ref(&mine)
        );
        assert_eq!(counts_by_book(&conn, anna).unwrap().len(), 1);
        // Another profile's annotation id is "not found".
        assert!(get(&conn, P, &hers.id).unwrap().is_none());
        assert!(
            set_note(&conn, P, &hers.id, Some("x"), 5)
                .unwrap()
                .is_none()
        );
        assert!(delete(&conn, P, &hers.id, 5).unwrap().is_none());
        assert!(
            get(&conn, anna, &hers.id)
                .unwrap()
                .unwrap()
                .deleted_at
                .is_none()
        );

        save_position(&conn, P, &position_at(b"k", 5, 10)).unwrap();
        save_position(&conn, anna, &position_at(b"k", 9, 20)).unwrap();
        assert_eq!(progress_by_book(&conn, anna).unwrap().len(), 1);
        assert_eq!(positions_for_key(&conn, b"k").unwrap().len(), 2);
        assert!(set_finished(&conn, anna, b"k", true, 30).unwrap());
        assert_eq!(reading_list(&conn, P).unwrap().len(), 1);
        assert!(reading_list(&conn, anna).unwrap().is_empty());
        assert_eq!(dismiss_all(&conn, P, 40).unwrap(), 1);

        // Moving positions keeps each profile's own block and dismissal.
        save_position(&conn, anna, &position_at(b"k", 9, 50)).unwrap();
        let to = snapshot(b"new");
        move_position(&conn, P, b"k", &to, b(6), 300).unwrap();
        move_position(&conn, anna, b"k", &to, b(7), 400).unwrap();
        assert!(
            reading_list(&conn, P).unwrap().is_empty(),
            "still dismissed"
        );
        // Anna marked the book finished before: reading on and moving keep the mark.
        let hers = position(&conn, anna, b"new").unwrap().unwrap();
        assert_eq!((hers.block, hers.finished_at), (b(7), Some(30)));
        assert!(reading_list(&conn, anna).unwrap().is_empty());

        // Library-wide maintenance covers both; deleting a profile removes its rows.
        remove_group(&conn, b"k", 60).unwrap();
        assert!(for_book(&conn, anna, b"k").unwrap().is_empty());
        restore_group(&conn, b"k").unwrap();
        assert_eq!(for_key(&conn, b"k").unwrap().len(), 2);
        remove_group(&conn, b"k", 60).unwrap();
        assert_eq!(purge_removed(&conn, 60).unwrap(), 2, "both profiles' rows");
        crate::profiles::store::delete(&conn, anna).unwrap();
        assert!(
            positions_for_key(&conn, b"new")
                .unwrap()
                .iter()
                .all(|(p, _)| *p == P)
        );
    }

    #[test]
    fn shared_reading_lists_only_sharing_profiles() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let reader = |name| {
            crate::profiles::store::create(&conn, name, 0, crate::profiles::Role::Reader, 0)
                .unwrap()
                .id
        };
        let (anna, ben) = (reader("Anna"), reader("Ben"));
        save_position(&conn, anna, &position_at(b"a", 1, 10)).unwrap();
        save_position(&conn, ben, &position_at(b"b", 1, 20)).unwrap();
        save_position(&conn, P, &position_at(b"c", 1, 30)).unwrap();
        assert!(
            shared_reading(&conn, P).unwrap().is_empty(),
            "off by default"
        );
        crate::profiles::store::set_sharing(&conn, anna, true).unwrap();
        crate::profiles::store::set_sharing(&conn, P, true).unwrap();
        let shared = shared_reading(&conn, P).unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(
            (shared[0].0, shared[0].1.book.key.clone()),
            (anna, b"a".to_vec())
        );
        // Never the own reading.
        let for_anna = shared_reading(&conn, anna).unwrap();
        assert_eq!(for_anna.len(), 1);
        assert_eq!(for_anna[0].0, P);
        set_finished(&conn, P, b"c", true, 40).unwrap();
        assert!(shared_reading(&conn, anna).unwrap().is_empty());
    }

    #[test]
    fn version_3_sessions_become_local_ones() {
        use crate::profiles::session::{self, Level, Token};
        use sha2::Digest as _;
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..3]).unwrap();
        conn.execute_batch(
            "UPDATE profiles SET pin_hash = '$argon2id$pin' WHERE id = 1;
             INSERT INTO profile_sessions (token_hash, profile_id, created_at, last_seen_at)
             VALUES (x'aa', 1, 5, 6);",
        )
        .unwrap();
        // A session as 0.15.0 stored it: the SHA-256 of a known token.
        let token = Token::from_cookie("old-session");
        let hash: [u8; 32] = sha2::Sha256::digest(b"old-session").into();
        conn.execute(
            "INSERT INTO profile_sessions (token_hash, profile_id, created_at, last_seen_at)
             VALUES (?1, 1, 5, 6)",
            [&hash],
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();

        let found = session::lookup(&conn, &token, 7).unwrap().unwrap();
        assert_eq!(
            (found.profile, found.level, found.remote),
            (P, Level::Local, false)
        );
        let owner = crate::profiles::store::get(&conn, P).unwrap().unwrap();
        assert!(owner.has_pin && !owner.has_password);
        let violations: i64 = conn
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(violations, 0);
    }

    #[test]
    fn file_database_is_migrated_and_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("userdata.sqlite");
        let id = {
            let data = UserData::open(&path).unwrap();
            insert(&data.lock(), P, &new(b"k", 2, "kept"), 1)
                .unwrap()
                .id
        };
        let data = UserData::open(&path).unwrap();
        let conn = data.lock();
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        assert!(get(&conn, P, &id).unwrap().is_some());
    }

    /// Letters kept before the read marks (v29) count as read, and none is marked as
    /// needing no reply.
    #[test]
    fn letters_kept_before_the_marks_count_as_read() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..28]).unwrap();
        conn.execute_batch(
            "INSERT INTO hub_letters (direction, letter_id, correspondent, library, address,
               name, text, at) VALUES ('in', 'l1', 'a', 'b', 'olga.smiths', 'Olga', 'Hi', 100);",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let marks: (Option<i64>, Option<i64>) = conn
            .query_row("SELECT read_at, no_reply_at FROM hub_letters", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(marks, (Some(100), None));
    }

    /// Access given before v30 is an admin's, with books.
    #[test]
    fn access_given_before_trusted_libraries_keeps_its_books() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..29]).unwrap();
        conn.execute_batch(
            "INSERT INTO hub_grants (account, sender_library, address, name, request_id,
               one_time, grant_key, read_token, reply_token, state, created_at)
             VALUES ('a', 'b', 'olga.smiths', 'Olga', 'r', x'00', x'00', 't', 'u',
               'granted', 100);",
        )
        .unwrap();
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let grant: (String, bool) = conn
            .query_row("SELECT origin, books FROM hub_grants", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(grant, ("manual".to_owned(), true));
    }

    #[test]
    fn newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("userdata.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(conn);
        let err = UserData::open(&path).unwrap_err();
        assert!(matches!(err, StorageError::NewerSchema { .. }), "{err}");
    }
}
