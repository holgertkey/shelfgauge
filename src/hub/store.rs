//! The hub database, `<data>/hub.sqlite`: libraries with their accounts, devices,
//! pairings and member invites, hub invite codes, publications and their blobs, sync
//! records.
//!
//! Written through one connection behind a mutex; the requests that only read use a
//! pool of read-only connections beside it (Phase A), so their functions take a
//! `&Connection` and never write.
//! Functions take a [`Connection`] and the current time (Unix seconds), so tests set
//! the clock. Secrets (library and device tokens, pairing and invite secrets, hub
//! invite codes) and login keys are stored as their SHA-256 only. Every lookup by token
//! is bound to the token's library or account: an id of another library behaves as
//! "not found".

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::config::{HubConfig, LibrariesConfig, PasswordsConfig, QuotasConfig, Registration};
use super::{AccountId, HubError, Secret};
use crate::publication::format::{BlobPath, PublicationId};
use crate::storage::migrations;
use shelfgauge_core::address::handle_skeleton;

/// Schema migrations of the hub database; index `i` upgrades version `i` to `i + 1`.
/// V3 starts a new series (V3 concept, decision 12: a V3 hub starts empty and keeps no
/// V2 data), marked by [`APPLICATION_ID`]. Append only from the first V3 release on.
pub(crate) const MIGRATIONS: &[&str] = &[
    V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11, V12, V13, V14, V15, V16, V17, V18, V19, V20, V21,
    V22,
];

/// `PRAGMA application_id` of a V3 hub database (`SGH3`); a database with data and
/// another id (a V2 hub, another program's) is refused ([`HubError::OtherDatabase`]).
pub(crate) const APPLICATION_ID: i32 = 0x5347_4833;

/// Version 1 of V3 (0.26): the schema of 0.25 started afresh, with room for the
/// phases to come.
///
/// - A library has a token (`token_hash`) of its own; its `owner` account (one per
///   library) is the library's, `reader` accounts are its members. `last_seen_at` of a
///   library is its token's, of an account its devices'. `first_used_at` is set by the
///   library's first real use (V3 Phase 44); `state` of a library and an account is
///   for suspension and delayed deletion (V3 Phases 41, 43).
/// - An account's password is the SHA-256 of the login key derived in the browser, the
///   salt and Argon2id parameters and the key bundle sealed under the wrapping key; all
///   NULL for an owner without a password. `password_changed_*` tell the account's
///   devices of the last change (`via`: `device`, `reset` or `library`).
/// - `member_invites` with an `account_id` reset that account's password, without one
///   create an account; `payload` is sealed by the library under the invite's one-time
///   key. `public_id` is kept by the account it created (`invite_id`).
/// - `hub_invites` are the operator's codes for creating a library.
/// - `hub_secret.key` makes the stable fake salts of unknown addresses.
/// - `records.data` NULL is a tombstone: a deleted record keeps its row and gets a new
///   `seq`, so other clients learn about the deletion.
/// - `takedowns` remembers taken-down publication ids, which cannot be uploaded again.
/// - `catalog_blobs` holds the libraries' catalogs (`index`, `c/<n>`, `t/<cover id>`):
///   small, they go with their library by the cascade; `size` is `length(data)`.
/// - `hub_bytes` keeps the bytes of all blobs, records and catalog blobs in one row
///   (triggers), so `max_total_bytes` is checked without summing every row.
const V1: &str = r#"
CREATE TABLE takedowns (
    public_id BLOB    PRIMARY KEY,
    taken_at  INTEGER NOT NULL
);

CREATE TABLE hub_bytes (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    bytes INTEGER NOT NULL
);

INSERT INTO hub_bytes (id, bytes) VALUES (1, 0);

CREATE TABLE hub_secret (
    id  INTEGER PRIMARY KEY CHECK (id = 1),
    key BLOB    NOT NULL
);

INSERT INTO hub_secret (id, key) VALUES (1, randomblob(32));

CREATE TABLE hub_invites (
    code_hash  BLOB    PRIMARY KEY,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE TABLE libraries (
    id               INTEGER PRIMARY KEY,
    public_id        BLOB    NOT NULL UNIQUE,
    handle           TEXT    NOT NULL UNIQUE,
    token_hash       BLOB    NOT NULL UNIQUE,
    created_at       INTEGER NOT NULL,
    last_seen_at     INTEGER NOT NULL,
    max_bytes        INTEGER,
    max_publications INTEGER,
    first_used_at    INTEGER,
    state            TEXT    NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'suspended'))
);

CREATE TABLE accounts (
    id                      INTEGER PRIMARY KEY,
    library_id              INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    public_id               BLOB    NOT NULL UNIQUE,
    name                    TEXT    NOT NULL,
    role                    TEXT    NOT NULL CHECK (role IN ('owner', 'reader')),
    login_hash              BLOB,
    salt                    BLOB,
    kdf_memory              INTEGER,
    kdf_iterations          INTEGER,
    bundle                  BLOB,
    invite_id               BLOB,
    password_changed_at     INTEGER,
    password_changed_via    TEXT,
    password_changed_device INTEGER,
    seq                     INTEGER NOT NULL DEFAULT 0,
    created_at              INTEGER NOT NULL,
    last_seen_at            INTEGER NOT NULL,
    state                   TEXT    NOT NULL DEFAULT 'active'
                            CHECK (state IN ('active', 'suspended', 'deleting')),
    UNIQUE (library_id, name)
);

CREATE UNIQUE INDEX accounts_owner ON accounts (library_id) WHERE role = 'owner';

CREATE TABLE devices (
    id           INTEGER PRIMARY KEY,
    account_id   INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    token_hash   BLOB    NOT NULL UNIQUE,
    name         BLOB,
    created_at   INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
);

CREATE INDEX devices_account ON devices (account_id);

CREATE TABLE pairings (
    secret_hash BLOB    PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    expires_at  INTEGER NOT NULL
);

CREATE TABLE member_invites (
    id          INTEGER PRIMARY KEY,
    public_id   BLOB    NOT NULL UNIQUE,
    library_id  INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    secret_hash BLOB    NOT NULL UNIQUE,
    account_id  INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    payload     BLOB    NOT NULL,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL
);

CREATE INDEX member_invites_library ON member_invites (library_id);

CREATE TABLE publications (
    id             INTEGER PRIMARY KEY,
    public_id      BLOB    NOT NULL UNIQUE,
    library_id     INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    created_at     INTEGER NOT NULL,
    last_opened_at INTEGER NOT NULL
);

CREATE INDEX publications_library ON publications (library_id);

CREATE TABLE blobs (
    publication_id INTEGER NOT NULL REFERENCES publications (id) ON DELETE CASCADE,
    path           TEXT    NOT NULL,
    size           INTEGER NOT NULL,
    PRIMARY KEY (publication_id, path)
) WITHOUT ROWID;

CREATE TABLE records (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL,
    record_id  TEXT    NOT NULL,
    seq        INTEGER NOT NULL,
    data       BLOB,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (account_id, kind, record_id)
) WITHOUT ROWID;

CREATE UNIQUE INDEX records_seq ON records (account_id, seq);

CREATE TRIGGER blobs_added AFTER INSERT ON blobs BEGIN
    UPDATE hub_bytes SET bytes = bytes + NEW.size WHERE id = 1;
END;

CREATE TRIGGER blobs_resized AFTER UPDATE OF size ON blobs BEGIN
    UPDATE hub_bytes SET bytes = bytes - OLD.size + NEW.size WHERE id = 1;
END;

CREATE TRIGGER blobs_removed AFTER DELETE ON blobs BEGIN
    UPDATE hub_bytes SET bytes = bytes - OLD.size WHERE id = 1;
END;

CREATE TRIGGER records_added AFTER INSERT ON records BEGIN
    UPDATE hub_bytes SET bytes = bytes + coalesce(length(NEW.data), 0) WHERE id = 1;
END;

CREATE TRIGGER records_changed AFTER UPDATE OF data ON records BEGIN
    UPDATE hub_bytes
    SET bytes = bytes - coalesce(length(OLD.data), 0) + coalesce(length(NEW.data), 0)
    WHERE id = 1;
END;

CREATE TRIGGER records_removed AFTER DELETE ON records BEGIN
    UPDATE hub_bytes SET bytes = bytes - coalesce(length(OLD.data), 0) WHERE id = 1;
END;

CREATE TABLE catalog_blobs (
    id         INTEGER PRIMARY KEY,
    library_id INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    path       TEXT    NOT NULL,
    size       INTEGER NOT NULL,
    data       BLOB    NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (library_id, path)
);

CREATE TRIGGER catalog_blobs_added AFTER INSERT ON catalog_blobs BEGIN
    UPDATE hub_bytes SET bytes = bytes + NEW.size WHERE id = 1;
END;

CREATE TRIGGER catalog_blobs_resized AFTER UPDATE OF size ON catalog_blobs BEGIN
    UPDATE hub_bytes SET bytes = bytes - OLD.size + NEW.size WHERE id = 1;
END;

CREATE TRIGGER catalog_blobs_removed AFTER DELETE ON catalog_blobs BEGIN
    UPDATE hub_bytes SET bytes = bytes - OLD.size WHERE id = 1;
END;
"#;

/// Version 2 of V3 (Phase 41): the operator's tools.
///
/// - `operator_log`: every managing command, append-only (triggers refuse UPDATE and
///   DELETE); libraries and accounts by internal id, kept after they are deleted.
/// - `hub_status`: one row the serving hub writes every minute (its start, version,
///   the hash of the `hub.toml` it read, its in-memory counters as JSON), read by
///   `hub status`.
/// - `library_notices`: what the operator did to a library or one of its accounts,
///   with the reason, read by the library's token only.
/// - `hub_notice`: the operator's message to everyone (`hub notice`), at most one.
const V2: &str = r#"
CREATE TABLE operator_log (
    id         INTEGER PRIMARY KEY,
    at         INTEGER NOT NULL,
    action     TEXT    NOT NULL,
    library_id INTEGER,
    account_id INTEGER,
    detail     TEXT    NOT NULL DEFAULT '',
    reason     TEXT    NOT NULL DEFAULT ''
);

CREATE TRIGGER operator_log_kept BEFORE UPDATE ON operator_log BEGIN
    SELECT RAISE(ABORT, 'the operator log is append-only');
END;

CREATE TRIGGER operator_log_not_deleted BEFORE DELETE ON operator_log BEGIN
    SELECT RAISE(ABORT, 'the operator log is append-only');
END;

CREATE TABLE hub_status (
    id          INTEGER PRIMARY KEY CHECK (id = 1),
    started_at  INTEGER NOT NULL,
    written_at  INTEGER NOT NULL,
    version     TEXT    NOT NULL,
    config_hash BLOB    NOT NULL,
    counters    TEXT    NOT NULL
);

CREATE TABLE library_notices (
    id         INTEGER PRIMARY KEY,
    library_id INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    kind       TEXT    NOT NULL,
    account    BLOB,
    detail     TEXT    NOT NULL DEFAULT '',
    reason     TEXT    NOT NULL DEFAULT ''
);

CREATE INDEX library_notices_library ON library_notices (library_id);

CREATE TABLE hub_notice (
    id     INTEGER PRIMARY KEY CHECK (id = 1),
    text   TEXT    NOT NULL,
    set_at INTEGER NOT NULL
);
"#;

/// Version 3 of V3 (Phase 42): the personal key.
///
/// - `accounts.bundle_rev` counts the writes of the key bundle (now a list of key
///   slots: the account key and the personal key's generations); a device's password
///   change names the revision it read, so two devices never drop each other's slots.
/// - `accounts.restore_seq`: the account's `seq` after the last batch the library
///   restored from its sealed backup; a restore goes on only while no personal record
///   came after it.
/// - `pairings.payload`: the key slots, sealed by the device or the library under the
///   pairing link's one-time key; a pairing of any account, not the owner's only.
/// - The record kinds `shelf_item`, `annotation` and `position` of 0.25's development
///   builds are gone (personal records are kind `p`, a library's books on a member's
///   shelf `delivery`); no V3 release had them.
const V3: &str = r#"
ALTER TABLE accounts ADD COLUMN bundle_rev INTEGER NOT NULL DEFAULT 0;

ALTER TABLE accounts ADD COLUMN restore_seq INTEGER;

DROP TABLE pairings;

CREATE TABLE pairings (
    secret_hash BLOB    PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    payload     BLOB    NOT NULL,
    expires_at  INTEGER NOT NULL
);

DELETE FROM records WHERE kind IN ('shelf_item', 'annotation', 'position');
"#;

/// Version 4 of V3 (Phase 43): recovery and the account's end.
///
/// - `accounts.bundle_generations`: the personal key generations the bundle's slots
///   hold, as the writing client says (`1,2`; empty for none), in clear beside it, so
///   a device holding a generation the bundle lacks can offer to seal it.
/// - `accounts.recovery`: the key slots sealed under the recovery code's wrapping key
///   (V3 Phase 43), `recovery_hash` the SHA-256 of the code's recovery login,
///   `recovery_generations` the generations it holds, `recovery_rev` its writes.
/// - `accounts.delete_at`: the admin deleted the account; it goes at this time and is
///   read only until then (sign-in, reading and Export stay).
const V4: &str = r#"
ALTER TABLE accounts ADD COLUMN bundle_generations TEXT NOT NULL DEFAULT '';

ALTER TABLE accounts ADD COLUMN recovery BLOB;

ALTER TABLE accounts ADD COLUMN recovery_hash BLOB;

ALTER TABLE accounts ADD COLUMN recovery_generations TEXT NOT NULL DEFAULT '';

ALTER TABLE accounts ADD COLUMN recovery_rev INTEGER NOT NULL DEFAULT 0;

ALTER TABLE accounts ADD COLUMN delete_at INTEGER;

CREATE INDEX accounts_delete_at ON accounts (delete_at) WHERE delete_at IS NOT NULL;
"#;

/// Version 5 of V3 (Phase 44): registration and probation.
///
/// - `libraries.handle_skeleton`: the handle's lookalike skeleton
///   (`shelfgauge_core::address::handle_skeleton`; filled in Rust after the migration);
///   not unique, as libraries made before may share one. A new handle is refused
///   when its skeleton is taken here or in `retired_handles`.
/// - `libraries.reg_network`: the client network of the registration (an IPv4 /24 or
///   an IPv6 /64, never the address), kept during probation only.
/// - `libraries.probation_until`: when probation ends, if the operator ended or
///   extended it; NULL = `created_at + [libraries] probation_days`.
/// - `libraries.established_at`: the library holds its handle (decision 12);
///   `active_days` counts the UTC days its own token made a request, `last_active_day`
///   the last of them (days since 1970).
/// - `libraries.invites_day`, `invites_count`: the new member invites of the UTC day.
/// - `retired_handles`: the handles of deleted established libraries (no id).
/// - `spent_challenges`: the SHA-256 of the proof-of-work challenges used, until they
///   expire; `registrations`: when libraries were created (the hub-wide pace);
///   `registration_pause`: the operator's pause; `denied_networks`: the networks no
///   library may be registered from.
/// - `first_used_at` is set for the libraries that have a device or a publication.
const V5: &str = r#"
ALTER TABLE libraries ADD COLUMN handle_skeleton TEXT;

ALTER TABLE libraries ADD COLUMN reg_network TEXT;

ALTER TABLE libraries ADD COLUMN probation_until INTEGER;

ALTER TABLE libraries ADD COLUMN established_at INTEGER;

ALTER TABLE libraries ADD COLUMN active_days INTEGER NOT NULL DEFAULT 0;

ALTER TABLE libraries ADD COLUMN last_active_day INTEGER;

ALTER TABLE libraries ADD COLUMN invites_day INTEGER;

ALTER TABLE libraries ADD COLUMN invites_count INTEGER NOT NULL DEFAULT 0;

CREATE INDEX libraries_skeleton ON libraries (handle_skeleton);

CREATE TABLE retired_handles (
    handle     TEXT    PRIMARY KEY,
    skeleton   TEXT    NOT NULL,
    retired_at INTEGER NOT NULL
);

CREATE INDEX retired_handles_skeleton ON retired_handles (skeleton);

CREATE TABLE spent_challenges (
    hash       BLOB    PRIMARY KEY,
    expires_at INTEGER NOT NULL
);

CREATE TABLE registrations (
    at INTEGER NOT NULL
);

CREATE INDEX registrations_at ON registrations (at);

CREATE TABLE registration_pause (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    until INTEGER NOT NULL
);

CREATE TABLE denied_networks (
    network  TEXT    PRIMARY KEY,
    added_at INTEGER NOT NULL
);

UPDATE libraries SET first_used_at = created_at
WHERE first_used_at IS NULL
  AND (EXISTS (SELECT 1 FROM devices d JOIN accounts a ON a.id = d.account_id
               WHERE a.library_id = libraries.id)
       OR EXISTS (SELECT 1 FROM publications p WHERE p.library_id = libraries.id));
"#;

/// Version 6 of V3 (Phase 48): library keys, their changes and the card.
///
/// - `library_keys`: the library's current public key set (seal, mail, signing; S33)
///   and its generation; none until the library publishes one.
/// - `library_key_changes`: every signed announcement of a new set, kept while the
///   library exists (a reader may have pinned any earlier generation, S14).
/// - `library_cards`: the signed card, exactly as uploaded; dropped with a change of
///   keys or handle (it names both), until the library signs it again.
/// - `libraries.key_floor`: a new first set must have a higher generation (raised by
///   the operator's `reset-keys`, so a reset set never repeats a pinned generation).
const V6: &str = r#"
CREATE TABLE library_keys (
    library_id INTEGER PRIMARY KEY REFERENCES libraries (id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    seal       BLOB    NOT NULL,
    mail       BLOB    NOT NULL,
    signing    BLOB    NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE library_key_changes (
    library_id      INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    to_generation   INTEGER NOT NULL,
    from_generation INTEGER NOT NULL,
    data            BLOB    NOT NULL,
    signature       BLOB    NOT NULL,
    created_at      INTEGER NOT NULL,
    PRIMARY KEY (library_id, to_generation)
) WITHOUT ROWID;

CREATE TABLE library_cards (
    library_id INTEGER PRIMARY KEY REFERENCES libraries (id) ON DELETE CASCADE,
    data       BLOB    NOT NULL,
    signature  BLOB    NOT NULL,
    updated_at INTEGER NOT NULL
);

ALTER TABLE libraries ADD COLUMN key_floor INTEGER NOT NULL DEFAULT 0;
"#;

/// Version 7 of V3 (Phase 49): libraries' mailboxes, reply and read tokens, blocks.
///
/// - `mailbox`: records written to a library by accounts of other libraries, one per
///   `(library, record_id)` (the client's id, a resend writes nothing twice), the
///   sender stamped from the device token; `data` NULL a tombstone (withdrawn or
///   handled), `seq` per library (`libraries.mailbox_seq`); swept after `expires_at`.
///   At most one open access request per sender and library. `reply_hash` names the
///   reply token given with the record (withdrawing the record revokes it).
/// - `reply_tokens`: what a requester gave a library with a request (the SHA-256 of
///   the token), to write `inbox` records into the requester's account;
///   `reply_records` the records each token wrote (to count and delete them).
/// - `read_tokens`: a library's read tokens (one per person granted access).
/// - `blocks`: accounts a library (later an account) refuses; the pattern stays empty
///   (S9).
const V7: &str = r#"
ALTER TABLE libraries ADD COLUMN mailbox_seq INTEGER NOT NULL DEFAULT 0;

CREATE TABLE mailbox (
    library_id        INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    record_id         TEXT    NOT NULL,
    kind              TEXT    NOT NULL,
    sender_account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    seq               INTEGER NOT NULL,
    data              BLOB,
    created_at        INTEGER NOT NULL,
    expires_at        INTEGER NOT NULL,
    reply_hash        BLOB,
    PRIMARY KEY (library_id, record_id)
) WITHOUT ROWID;

CREATE UNIQUE INDEX mailbox_seq ON mailbox (library_id, seq);

CREATE UNIQUE INDEX mailbox_open_request ON mailbox (library_id, sender_account_id)
    WHERE kind = 'access_request' AND data IS NOT NULL;

CREATE INDEX mailbox_sender ON mailbox (sender_account_id);

CREATE INDEX mailbox_expires ON mailbox (expires_at);

CREATE TRIGGER mailbox_added AFTER INSERT ON mailbox BEGIN
    UPDATE hub_bytes SET bytes = bytes + coalesce(length(NEW.data), 0) WHERE id = 1;
END;

CREATE TRIGGER mailbox_changed AFTER UPDATE OF data ON mailbox BEGIN
    UPDATE hub_bytes
    SET bytes = bytes - coalesce(length(OLD.data), 0) + coalesce(length(NEW.data), 0)
    WHERE id = 1;
END;

CREATE TRIGGER mailbox_removed AFTER DELETE ON mailbox BEGIN
    UPDATE hub_bytes SET bytes = bytes - coalesce(length(OLD.data), 0) WHERE id = 1;
END;

CREATE TABLE reply_tokens (
    hash       BLOB    PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    library_id INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX reply_tokens_account ON reply_tokens (account_id);

CREATE INDEX reply_tokens_library ON reply_tokens (library_id);

CREATE TABLE reply_records (
    token_hash BLOB    NOT NULL REFERENCES reply_tokens (hash) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    record_id  TEXT    NOT NULL,
    PRIMARY KEY (token_hash, record_id)
) WITHOUT ROWID;

CREATE TABLE read_tokens (
    hash       BLOB    PRIMARY KEY,
    library_id INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX read_tokens_library ON read_tokens (library_id);

CREATE TABLE blocks (
    id              INTEGER PRIMARY KEY,
    blocker_library INTEGER REFERENCES libraries (id) ON DELETE CASCADE,
    blocker_account INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    blocked_account INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    pattern         TEXT    CHECK (pattern IS NULL),
    created_at      INTEGER NOT NULL,
    CHECK ((blocker_library IS NULL) <> (blocker_account IS NULL)),
    CHECK (blocked_account IS NOT NULL OR pattern IS NOT NULL)
);

CREATE UNIQUE INDEX blocks_by_library ON blocks (blocker_library, blocked_account)
    WHERE blocker_library IS NOT NULL;

CREATE INDEX blocks_blocked ON blocks (blocked_account);
"#;

/// Version 8 of V3 (Phase 50): the mode of a library's card, kept when the card is
/// accepted (`closed` or `on_request`), so a mailbox write reads a column instead of
/// the signed card. Every card before was `closed`.
const V8: &str = r#"
ALTER TABLE library_cards ADD COLUMN mode TEXT NOT NULL DEFAULT 'closed';
"#;

/// Version 9 of V3 (Phase 56): the operator's tools for Stage 2.
///
/// - `library_days`: each library's outward counters of the current UTC day
///   (`day`: days since 1970) as JSON (`operator::LibraryDay`), rewritten by the
///   serving hub once a minute; rows of an earlier day are replaced, no history.
/// - `mail_pause`: the operator's pause of all outward mail (mailbox and reply
///   writes) until `until`.
const V9: &str = r#"
CREATE TABLE library_days (
    library_id INTEGER PRIMARY KEY REFERENCES libraries (id) ON DELETE CASCADE,
    day        INTEGER NOT NULL,
    counters   TEXT    NOT NULL
);

CREATE TABLE mail_pause (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    until INTEGER NOT NULL
);
"#;

/// Version 10 of V3 (Phase 52): copies a library shares with the people of other
/// libraries it granted access.
///
/// - `publications.scope`: `library` (for its members, as before) or `audience` (a
///   shared copy, its manifest header naming that scope); set when its first blob is
///   uploaded and never changed.
/// - `publications.expires_at`: when a shared copy goes, however often it is read
///   (NULL for the members' copies, which expire by `last_opened_at`).
const V10: &str = r#"
ALTER TABLE publications ADD COLUMN scope TEXT NOT NULL DEFAULT 'library'
    CHECK (scope IN ('library', 'audience'));
ALTER TABLE publications ADD COLUMN expires_at INTEGER;
CREATE INDEX publications_expires ON publications (expires_at) WHERE expires_at IS NOT NULL;
"#;

/// Version 11 of V3: the numbers of libraries, accounts and devices are never given
/// twice. SQLite gives a new row the highest number + 1, so a row created after the
/// highest one was deleted took its number, and with it what the hub keeps by number
/// in memory (lookup and other limits, the day's counters) and what the operator log
/// says of it.
///
/// - `id_floors`: the highest number each table ever gave, kept by its `AFTER INSERT`
///   trigger; new rows take [`next_id`] (above it and above every row).
const V11: &str = r#"
CREATE TABLE id_floors (
    tbl  TEXT    PRIMARY KEY CHECK (tbl IN ('libraries', 'accounts', 'devices')),
    last INTEGER NOT NULL
);
INSERT INTO id_floors (tbl, last) SELECT 'libraries', coalesce(max(id), 0) FROM libraries;
INSERT INTO id_floors (tbl, last) SELECT 'accounts', coalesce(max(id), 0) FROM accounts;
INSERT INTO id_floors (tbl, last) SELECT 'devices', coalesce(max(id), 0) FROM devices;
CREATE TRIGGER libraries_floor AFTER INSERT ON libraries BEGIN
    UPDATE id_floors SET last = max(last, NEW.id) WHERE tbl = 'libraries';
END;
CREATE TRIGGER accounts_floor AFTER INSERT ON accounts BEGIN
    UPDATE id_floors SET last = max(last, NEW.id) WHERE tbl = 'accounts';
END;
CREATE TRIGGER devices_floor AFTER INSERT ON devices BEGIN
    UPDATE id_floors SET last = max(last, NEW.id) WHERE tbl = 'devices';
END;
"#;

/// Version 12 of V3 (Phase 53): letters between people of the hub.
///
/// - `accounts.mail_from`: who may write to the account besides its own library
///   (`library`: nobody else; `contacts`: also the accounts of `mail_allow`).
/// - `mail_keys`: each account's current public mail key and its generation (the
///   personal key's), put by its devices, only ever to a higher generation.
/// - `mail_stamps`: the hub's stamp of each delivered letter (a `records` row of kind
///   `mail`): the sender's public ids, address and mail key generation at delivery and
///   the letter's own id; served only to the account's devices, never to the library's
///   token, and gone with the letter.
/// - `mail_allow`: accounts an account takes letters from in `contacts` mode (the
///   ones it wrote to, and those it allowed by address).
/// - `mail_allowances`: a library may reply to a letter in its mailbox from that
///   sender until `until` (each new letter of the sender renews them all).
/// - `blocks_by_account`: an account's blocks (the `blocker_account` column of V7).
const V12: &str = r#"
ALTER TABLE accounts ADD COLUMN mail_from TEXT NOT NULL DEFAULT 'library'
    CHECK (mail_from IN ('library', 'contacts'));

CREATE TABLE mail_keys (
    account_id INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    public     BLOB    NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE mail_stamps (
    account_id        INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    record_id         TEXT    NOT NULL,
    letter_id         TEXT    NOT NULL,
    sender_kind       TEXT    NOT NULL CHECK (sender_kind IN ('person', 'library')),
    sender            BLOB    NOT NULL,
    sender_library    BLOB    NOT NULL,
    sender_address    TEXT    NOT NULL,
    sender_generation INTEGER NOT NULL,
    created_at        INTEGER NOT NULL,
    PRIMARY KEY (account_id, record_id)
) WITHOUT ROWID;

CREATE TRIGGER mail_stamp_emptied AFTER UPDATE OF data ON records
WHEN NEW.kind = 'mail' AND NEW.data IS NULL BEGIN
    DELETE FROM mail_stamps WHERE account_id = NEW.account_id AND record_id = NEW.record_id;
END;

CREATE TRIGGER mail_stamp_removed AFTER DELETE ON records
WHEN OLD.kind = 'mail' BEGIN
    DELETE FROM mail_stamps WHERE account_id = OLD.account_id AND record_id = OLD.record_id;
END;

CREATE TABLE mail_allow (
    account_id      INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    allowed_account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    created_at      INTEGER NOT NULL,
    PRIMARY KEY (account_id, allowed_account)
) WITHOUT ROWID;

CREATE INDEX mail_allow_allowed ON mail_allow (allowed_account);

CREATE TABLE mail_allowances (
    library_id     INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    sender_account INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    record_id      TEXT    NOT NULL,
    until          INTEGER NOT NULL,
    PRIMARY KEY (library_id, sender_account, record_id)
) WITHOUT ROWID;

CREATE INDEX mail_allowances_until ON mail_allowances (until);

CREATE UNIQUE INDEX blocks_by_account ON blocks (blocker_account, blocked_account)
    WHERE blocker_account IS NOT NULL;
"#;

/// Version 13 (V3 Phase 53): letters to a library are kept from loss.
///
/// - `libraries.reads_letters`: set once the library's software says it reads letters
///   (`letters=1` on `GET /api/library/pending` or `PUT /api/library/card`); until then the hub refuses letters
///   to it as to a closed library, so an older library never deletes a letter it
///   cannot open while the writer was told it was delivered.
/// - `mailbox.sender_mail_generation`, `sender_mail_public`: the writer's mail key when
///   a letter was written, served with it (the writer may change keys before the
///   library pulls).
const V13: &str = r#"
ALTER TABLE libraries ADD COLUMN reads_letters INTEGER NOT NULL DEFAULT 0
    CHECK (reads_letters IN (0, 1));
ALTER TABLE mailbox ADD COLUMN sender_mail_generation INTEGER;
ALTER TABLE mailbox ADD COLUMN sender_mail_public BLOB;
"#;

/// Version 14 (V3 Phase 53): `mail_stamps.sender_public`, the sender's public mail key
/// at the delivery, served with the stamp: the reader opens the letter with it and
/// checks it against the key it pinned for the sender.
const V14: &str = r#"
ALTER TABLE mail_stamps ADD COLUMN sender_public BLOB;
"#;

/// Version 15 (Phase A): what each library stores, kept by triggers as `hub_bytes` is,
/// so the quota checks and `GET /api/account` read two numbers instead of summing
/// every blob and record of the library ([`usage`] keeps the sums, the same three).
///
/// - `libraries.used_bytes`: its blobs, catalog blobs and its accounts' records
///   (`length(data)`, tombstones 0); `publication_count`: its publications. Filled from
///   the sums here.
/// - A cascade deletes the parent row before its children, so a child's trigger finds
///   no parent then: a deleted publication (or account) takes its blobs' (records')
///   bytes off in a `BEFORE DELETE` trigger of its own, and the children's triggers do
///   nothing in a cascade. A deleted library needs nothing.
const V15: &str = r#"
ALTER TABLE libraries ADD COLUMN used_bytes INTEGER NOT NULL DEFAULT 0;
ALTER TABLE libraries ADD COLUMN publication_count INTEGER NOT NULL DEFAULT 0;

UPDATE libraries SET
    used_bytes =
        coalesce((SELECT sum(b.size) FROM blobs b
                  JOIN publications p ON p.id = b.publication_id
                  WHERE p.library_id = libraries.id), 0)
      + coalesce((SELECT sum(size) FROM catalog_blobs WHERE library_id = libraries.id), 0)
      + coalesce((SELECT sum(length(r.data)) FROM records r
                  JOIN accounts a ON a.id = r.account_id
                  WHERE a.library_id = libraries.id), 0),
    publication_count = (SELECT count(*) FROM publications WHERE library_id = libraries.id);

CREATE TRIGGER usage_publications_added AFTER INSERT ON publications BEGIN
    UPDATE libraries SET publication_count = publication_count + 1 WHERE id = NEW.library_id;
END;

CREATE TRIGGER usage_publications_removed BEFORE DELETE ON publications BEGIN
    UPDATE libraries SET
        publication_count = publication_count - 1,
        used_bytes = used_bytes
            - coalesce((SELECT sum(size) FROM blobs WHERE publication_id = OLD.id), 0)
    WHERE id = OLD.library_id;
END;

CREATE TRIGGER usage_blobs_added AFTER INSERT ON blobs BEGIN
    UPDATE libraries SET used_bytes = used_bytes + NEW.size
    WHERE id = (SELECT library_id FROM publications WHERE id = NEW.publication_id);
END;

CREATE TRIGGER usage_blobs_resized AFTER UPDATE OF size ON blobs BEGIN
    UPDATE libraries SET used_bytes = used_bytes - OLD.size + NEW.size
    WHERE id = (SELECT library_id FROM publications WHERE id = NEW.publication_id);
END;

CREATE TRIGGER usage_blobs_removed AFTER DELETE ON blobs BEGIN
    UPDATE libraries SET used_bytes = used_bytes - OLD.size
    WHERE id = (SELECT library_id FROM publications WHERE id = OLD.publication_id);
END;

CREATE TRIGGER usage_catalog_blobs_added AFTER INSERT ON catalog_blobs BEGIN
    UPDATE libraries SET used_bytes = used_bytes + NEW.size WHERE id = NEW.library_id;
END;

CREATE TRIGGER usage_catalog_blobs_resized AFTER UPDATE OF size ON catalog_blobs BEGIN
    UPDATE libraries SET used_bytes = used_bytes - OLD.size + NEW.size
    WHERE id = NEW.library_id;
END;

CREATE TRIGGER usage_catalog_blobs_removed AFTER DELETE ON catalog_blobs BEGIN
    UPDATE libraries SET used_bytes = used_bytes - OLD.size WHERE id = OLD.library_id;
END;

CREATE TRIGGER usage_accounts_removed BEFORE DELETE ON accounts BEGIN
    UPDATE libraries SET used_bytes = used_bytes
        - coalesce((SELECT sum(length(data)) FROM records WHERE account_id = OLD.id), 0)
    WHERE id = OLD.library_id;
END;

CREATE TRIGGER usage_records_added AFTER INSERT ON records BEGIN
    UPDATE libraries SET used_bytes = used_bytes + coalesce(length(NEW.data), 0)
    WHERE id = (SELECT library_id FROM accounts WHERE id = NEW.account_id);
END;

CREATE TRIGGER usage_records_changed AFTER UPDATE OF data ON records BEGIN
    UPDATE libraries SET used_bytes = used_bytes
        - coalesce(length(OLD.data), 0) + coalesce(length(NEW.data), 0)
    WHERE id = (SELECT library_id FROM accounts WHERE id = NEW.account_id);
END;

CREATE TRIGGER usage_records_removed AFTER DELETE ON records BEGIN
    UPDATE libraries SET used_bytes = used_bytes - coalesce(length(OLD.data), 0)
    WHERE id = (SELECT library_id FROM accounts WHERE id = OLD.account_id);
END;
"#;

/// Version 16 (Phase A, decision 10): a catalog blob's `tag`, new and random at every write,
/// answered as its `ETag`; a read whose `If-None-Match` names it gets `304` without
/// the data being read.
const V16: &str = r#"
ALTER TABLE catalog_blobs ADD COLUMN tag BLOB NOT NULL DEFAULT x'';
UPDATE catalog_blobs SET tag = randomblob(16);
"#;

/// Version 17 (V3 Phase 48.1): the library's recovery code.
///
/// - `library_vaults`: the library's vault, sealed by the library under a key from
///   its recovery code (opaque to the hub), with the SHA-256 of the code's recovery
///   login; `rev` counts its writes (compare-and-swap).
/// - `library_recoveries`: a restore started with the code, handed out at `ready_at`
///   unless the library holding the current token cancels it first.
const V17: &str = r#"
CREATE TABLE library_vaults (
    library_id    INTEGER PRIMARY KEY REFERENCES libraries (id) ON DELETE CASCADE,
    recovery_hash BLOB    NOT NULL,
    data          BLOB    NOT NULL,
    rev           INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

CREATE TABLE library_recoveries (
    library_id INTEGER PRIMARY KEY REFERENCES libraries (id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    ready_at   INTEGER NOT NULL
);
"#;

/// Version 18 (V3 Phase 53.1): the passes of group conversations. `mail_passes` holds
/// the SHA-256 of each pass an account registered at **Join** (a letter that carries
/// it is accepted), with no group id; it goes with the account, at **Leave**, and when
/// the account's mail key starts a new generation (a new personal key: the secrets
/// are lost with the records, the starter invites again).
const V18: &str = r#"
CREATE TABLE mail_passes (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    hash       BLOB    NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (account_id, hash)
) WITHOUT ROWID;
"#;

/// Version 19 (V3 Phase 54): the addresses of the deleted are held.
///
/// - `held_names`: the name of an account that ended, with its public id, since
///   `held_at`: nobody in the library gets it until the daily sweep frees it after
///   `[libraries] name_reuse_days`.
/// - `retired_handles.established`: whether the deleted library was established (its
///   handle is freed after `handle_reuse_days`) or only used (`name_reuse_days`). Only
///   established ones were retired before.
const V19: &str = r#"
CREATE TABLE held_names (
    library_id INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    account    BLOB    NOT NULL,
    held_at    INTEGER NOT NULL,
    PRIMARY KEY (library_id, name)
) WITHOUT ROWID;

CREATE INDEX held_names_held_at ON held_names (held_at);

ALTER TABLE retired_handles ADD COLUMN established INTEGER NOT NULL DEFAULT 1;
"#;

/// Version 20 (V3 Phase 58): exchange with other hubs ([`super::network`]).
///
/// - `network_key`: the seed of this hub's Ed25519 key, made once
///   ([`super::network::ensure_key`]) and kept with the database's backup.
/// - `peers`: the hubs this one met or has a rule for: the pinned public key (none
///   before the first contact and after `forget-key`), when it was read last, when
///   another one was found (`changed_at`: the exchange is stopped; `seen`: that key), the
///   operator's rule, and the calls sent and accepted.
const V20: &str = r#"
CREATE TABLE network_key (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    generation INTEGER NOT NULL,
    seed       BLOB    NOT NULL
);

CREATE TABLE peers (
    id         INTEGER PRIMARY KEY,
    name       TEXT    NOT NULL UNIQUE,
    generation INTEGER,
    public     BLOB,
    rule       TEXT    CHECK (rule IN ('allow', 'deny')),
    checked_at INTEGER,
    changed_at INTEGER,
    seen       BLOB,
    sent       INTEGER NOT NULL DEFAULT 0,
    received   INTEGER NOT NULL DEFAULT 0,
    last_at    INTEGER
);
"#;

/// Version 21 (V3 Phase 58.1): senders and libraries of other hubs.
///
/// - `remote_accounts`: people of other hubs something here refers to: the hub (`peers`),
///   the ids and address as that hub stamped them last; swept when nothing does. An id
///   means something only together with its hub. A number is never given twice (V11).
/// - `mailbox`: the sender is an account of this hub or a remote one, never both.
/// - `reply_tokens`: likewise the account a token writes into (remote on the hub of the
///   library it was given to), and that library: of this hub, or `remote_library` of the
///   hub `library_peer` (on the hub of the account).
/// - `blocks`: likewise the blocked account.
/// - `libraries.takes_remote`: set once the library's software says it reads records of
///   other hubs; until then the hub refuses them for it, as `reads_letters` does.
///
/// The three tables are rebuilt as SQLite describes (a new one filled, the old one
/// dropped, the new one renamed). Foreign keys are off meanwhile, so `reply_records`
/// keeps its rows; `mailbox` gets its triggers after the copy, which `hub_bytes` counts
/// already.
const V21: &str = r#"
CREATE TABLE remote_accounts (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_id INTEGER NOT NULL REFERENCES peers (id) ON DELETE CASCADE,
    account BLOB    NOT NULL,
    library BLOB    NOT NULL,
    address TEXT    NOT NULL,
    seen_at INTEGER NOT NULL,
    UNIQUE (peer_id, account)
);

ALTER TABLE libraries ADD COLUMN takes_remote INTEGER NOT NULL DEFAULT 0
    CHECK (takes_remote IN (0, 1));

CREATE TABLE new_mailbox (
    library_id             INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    record_id              TEXT    NOT NULL,
    kind                   TEXT    NOT NULL,
    sender_account_id      INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    sender_remote          INTEGER REFERENCES remote_accounts (id) ON DELETE CASCADE,
    seq                    INTEGER NOT NULL,
    data                   BLOB,
    created_at             INTEGER NOT NULL,
    expires_at             INTEGER NOT NULL,
    reply_hash             BLOB,
    sender_mail_generation INTEGER,
    sender_mail_public     BLOB,
    PRIMARY KEY (library_id, record_id),
    CHECK ((sender_account_id IS NULL) <> (sender_remote IS NULL))
) WITHOUT ROWID;

INSERT INTO new_mailbox (library_id, record_id, kind, sender_account_id, seq, data,
                         created_at, expires_at, reply_hash, sender_mail_generation,
                         sender_mail_public)
SELECT library_id, record_id, kind, sender_account_id, seq, data, created_at, expires_at,
       reply_hash, sender_mail_generation, sender_mail_public
FROM mailbox;

DROP TABLE mailbox;
ALTER TABLE new_mailbox RENAME TO mailbox;

CREATE UNIQUE INDEX mailbox_seq ON mailbox (library_id, seq);

CREATE UNIQUE INDEX mailbox_open_request ON mailbox (library_id, sender_account_id)
    WHERE kind = 'access_request' AND data IS NOT NULL AND sender_account_id IS NOT NULL;

CREATE UNIQUE INDEX mailbox_open_remote ON mailbox (library_id, sender_remote)
    WHERE kind = 'access_request' AND data IS NOT NULL AND sender_remote IS NOT NULL;

CREATE INDEX mailbox_sender ON mailbox (sender_account_id);

CREATE INDEX mailbox_remote ON mailbox (sender_remote) WHERE sender_remote IS NOT NULL;

CREATE INDEX mailbox_expires ON mailbox (expires_at);

CREATE TRIGGER mailbox_added AFTER INSERT ON mailbox BEGIN
    UPDATE hub_bytes SET bytes = bytes + coalesce(length(NEW.data), 0) WHERE id = 1;
END;

CREATE TRIGGER mailbox_changed AFTER UPDATE OF data ON mailbox BEGIN
    UPDATE hub_bytes
    SET bytes = bytes - coalesce(length(OLD.data), 0) + coalesce(length(NEW.data), 0)
    WHERE id = 1;
END;

CREATE TRIGGER mailbox_removed AFTER DELETE ON mailbox BEGIN
    UPDATE hub_bytes SET bytes = bytes - coalesce(length(OLD.data), 0) WHERE id = 1;
END;

CREATE TABLE new_reply_tokens (
    hash           BLOB    PRIMARY KEY,
    account_id     INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    remote_account INTEGER REFERENCES remote_accounts (id) ON DELETE CASCADE,
    library_id     INTEGER REFERENCES libraries (id) ON DELETE CASCADE,
    library_peer   INTEGER REFERENCES peers (id) ON DELETE CASCADE,
    remote_library BLOB,
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL,
    CHECK ((account_id IS NULL) <> (remote_account IS NULL)),
    CHECK ((library_id IS NULL) <> (library_peer IS NULL)),
    CHECK ((library_peer IS NULL) = (remote_library IS NULL)),
    CHECK (account_id IS NOT NULL OR library_id IS NOT NULL)
) WITHOUT ROWID;

INSERT INTO new_reply_tokens (hash, account_id, library_id, created_at, expires_at)
SELECT hash, account_id, library_id, created_at, expires_at FROM reply_tokens;

DROP TABLE reply_tokens;
ALTER TABLE new_reply_tokens RENAME TO reply_tokens;

CREATE INDEX reply_tokens_account ON reply_tokens (account_id);

CREATE INDEX reply_tokens_remote ON reply_tokens (remote_account)
    WHERE remote_account IS NOT NULL;

CREATE INDEX reply_tokens_library ON reply_tokens (library_id);

CREATE INDEX reply_tokens_peer ON reply_tokens (library_peer) WHERE library_peer IS NOT NULL;

CREATE TABLE new_blocks (
    id              INTEGER PRIMARY KEY,
    blocker_library INTEGER REFERENCES libraries (id) ON DELETE CASCADE,
    blocker_account INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    blocked_account INTEGER REFERENCES accounts (id) ON DELETE CASCADE,
    blocked_remote  INTEGER REFERENCES remote_accounts (id) ON DELETE CASCADE,
    pattern         TEXT    CHECK (pattern IS NULL),
    created_at      INTEGER NOT NULL,
    CHECK ((blocker_library IS NULL) <> (blocker_account IS NULL)),
    CHECK ((blocked_account IS NOT NULL) + (blocked_remote IS NOT NULL)
           + (pattern IS NOT NULL) = 1)
);

INSERT INTO new_blocks (id, blocker_library, blocker_account, blocked_account, created_at)
SELECT id, blocker_library, blocker_account, blocked_account, created_at FROM blocks;

DROP TABLE blocks;
ALTER TABLE new_blocks RENAME TO blocks;

CREATE UNIQUE INDEX blocks_by_library ON blocks (blocker_library, blocked_account)
    WHERE blocker_library IS NOT NULL;

CREATE UNIQUE INDEX blocks_by_account ON blocks (blocker_account, blocked_account)
    WHERE blocker_account IS NOT NULL;

CREATE UNIQUE INDEX blocks_remote_by_library ON blocks (blocker_library, blocked_remote)
    WHERE blocker_library IS NOT NULL AND blocked_remote IS NOT NULL;

CREATE UNIQUE INDEX blocks_remote_by_account ON blocks (blocker_account, blocked_remote)
    WHERE blocker_account IS NOT NULL AND blocked_remote IS NOT NULL;

CREATE INDEX blocks_blocked ON blocks (blocked_account);

CREATE INDEX blocks_blocked_remote ON blocks (blocked_remote)
    WHERE blocked_remote IS NOT NULL;
"#;

/// Version 22 (V3 Phase 58.2): letters between hubs.
///
/// - `mail_stamps.sender_hub`: the sender's hub when it is another one; the ids and the
///   address beside it are that hub's.
/// - `mail_allow_elsewhere`, `mail_allowances_elsewhere`: as `mail_allow` and
///   `mail_allowances`, the other party a row of `remote_accounts` (which the sweep of
///   [`super::mailbox`] keeps while they name it).
/// - `mail_awaited`: an account here wrote to a library of another hub, whose letters it
///   takes until then.
const V22: &str = r#"
ALTER TABLE mail_stamps ADD COLUMN sender_hub TEXT;

CREATE TABLE mail_allow_elsewhere (
    account_id      INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    allowed_account INTEGER NOT NULL REFERENCES remote_accounts (id) ON DELETE CASCADE,
    created_at      INTEGER NOT NULL,
    PRIMARY KEY (account_id, allowed_account)
) WITHOUT ROWID;

CREATE INDEX mail_allow_elsewhere_allowed ON mail_allow_elsewhere (allowed_account);

CREATE TABLE mail_allowances_elsewhere (
    library_id     INTEGER NOT NULL REFERENCES libraries (id) ON DELETE CASCADE,
    sender_account INTEGER NOT NULL REFERENCES remote_accounts (id) ON DELETE CASCADE,
    record_id      TEXT    NOT NULL,
    until          INTEGER NOT NULL,
    PRIMARY KEY (library_id, sender_account, record_id)
) WITHOUT ROWID;

CREATE INDEX mail_allowances_elsewhere_sender ON mail_allowances_elsewhere (sender_account);

CREATE INDEX mail_allowances_elsewhere_until ON mail_allowances_elsewhere (until);

CREATE TABLE mail_awaited (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    peer_id    INTEGER NOT NULL REFERENCES peers (id) ON DELETE CASCADE,
    library    BLOB    NOT NULL,
    until      INTEGER NOT NULL,
    PRIMARY KEY (account_id, peer_id, library)
) WITHOUT ROWID;

CREATE INDEX mail_awaited_until ON mail_awaited (until);
"#;

/// The SQL of the number of a new row of `libraries`, `accounts` or `devices` (V11):
/// above every number the table ever gave, so a deleted row's number is never given
/// again.
macro_rules! next_id {
    ($table:literal) => {
        concat!(
            "(SELECT max(f.last, coalesce((SELECT max(id) FROM ",
            $table,
            "), 0)) + 1 FROM id_floors f WHERE f.tbl = '",
            $table,
            "')"
        )
    };
}

/// `last_seen_at` and `last_opened_at` are written at most this often (seconds).
const SEEN_INTERVAL: i64 = 3600;

/// How long a pairing secret is valid (seconds).
pub const PAIRING_TTL: i64 = 600;

/// The most accounts of a library, the owner's included (the profile limit of a
/// library); pending invites of new people count too.
pub const MAX_LIBRARY_ACCOUNTS: u64 = 64;

/// The length of a password salt in bytes.
pub const SALT_LEN: usize = shelfgauge_core::password::SALT_LEN;

/// Seconds per day.
pub(crate) const DAY: i64 = 86_400;

/// Opens (creating and migrating if needed) the hub database at `path`; refuses a
/// database with data that is not a V3 hub's ([`HubError::OtherDatabase`]: a V2 hub
/// or another program's), so a V3 hub starts only with an empty data folder.
pub(crate) fn open(path: &std::path::Path) -> Result<Connection, HubError> {
    let mut conn = crate::storage::open_wal(path)?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// SQLite's settings for a hub's connection (Phase A, decision 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tuning {
    /// The page cache, in bytes (`cache_size`).
    pub cache_bytes: u64,
    /// The bytes of the database mapped into memory (`mmap_size`; 0: none).
    pub mmap_bytes: u64,
}

/// Prepared statements each connection keeps (the hot paths' `prepare_cached`; the
/// default of 16 is fewer than they use).
pub const STATEMENT_CACHE: usize = 128;

/// Pages the WAL grows to before a commit checkpoints it itself (SQLite's default
/// is 1000, 4 MB). The hub checkpoints once a minute on a connection of its own
/// ([`checkpoint`]), so a request's commit rarely does it under the writer's turn.
pub const WAL_AUTOCHECKPOINT: u32 = 10_000;

/// Applies `tuning` to `conn`: the cache and mapping sizes, temporary tables in
/// memory, the statement cache and the WAL's checkpoint threshold.
pub(crate) fn tune(conn: &Connection, tuning: Tuning) -> rusqlite::Result<()> {
    // A negative cache_size is in KiB.
    conn.pragma_update(None, "cache_size", -((tuning.cache_bytes / 1024) as i64))?;
    conn.pragma_update(None, "mmap_size", tuning.mmap_bytes as i64)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "wal_autocheckpoint", WAL_AUTOCHECKPOINT)?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    Ok(())
}

/// What a checkpoint did: `(busy, frames in the WAL, frames copied back)`.
pub type Checkpoint = (bool, i64, i64);

/// Copies the WAL back into the database without waiting for anyone (`PASSIVE`):
/// frames a reader still needs stay for the next one. Run on a connection that is
/// not the writer's, so the requests never wait for it.
pub(crate) fn checkpoint(conn: &Connection) -> rusqlite::Result<Checkpoint> {
    conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
        Ok((r.get::<_, i64>(0)? != 0, r.get(1)?, r.get(2)?))
    })
}

/// Checks that `conn` is empty or a V3 hub database, brings it to the current schema
/// and marks it with [`APPLICATION_ID`].
fn migrate(conn: &mut Connection) -> Result<(), HubError> {
    let version: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let id: i32 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let tables: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table'",
        [],
        |r| r.get(0),
    )?;
    if id != APPLICATION_ID && (version != 0 || tables != 0) {
        return Err(HubError::OtherDatabase);
    }
    migrations::apply(conn, MIGRATIONS)?;
    if id != APPLICATION_ID {
        conn.pragma_update(None, "application_id", APPLICATION_ID)?;
    }
    fill_skeletons(conn)?;
    super::network::ensure_key(conn)
}

/// Sets the skeleton of the libraries that have none (made before migration V5).
fn fill_skeletons(conn: &Connection) -> Result<(), HubError> {
    let handles: Vec<(i64, String)> = {
        let mut stmt =
            conn.prepare("SELECT id, handle FROM libraries WHERE handle_skeleton IS NULL")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, handle) in handles {
        conn.execute(
            "UPDATE libraries SET handle_skeleton = ?2 WHERE id = ?1",
            params![id, handle_skeleton(&handle)],
        )?;
    }
    Ok(())
}

/// A migrated in-memory database (for tests).
#[cfg(test)]
pub(crate) fn open_in_memory() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::storage::configure(&conn).unwrap();
    migrate(&mut conn).unwrap();
    conn
}

/// The role of an account in its library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The library's own account (the owner profile's).
    Owner,
    /// A member invited by an admin.
    Reader,
}

impl Role {
    /// The role as stored and sent: `owner` or `reader`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Reader => "reader",
        }
    }

    fn parse(text: &str) -> Self {
        if text == "owner" {
            Self::Owner
        } else {
            Self::Reader
        }
    }
}

/// The device a token belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceAuth {
    /// The internal library id.
    pub library: i64,
    /// The internal account id.
    pub account: i64,
    /// The device id (unique on the hub).
    pub device: i64,
    /// The account's role.
    pub role: Role,
}

/// What a bearer token authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    /// A device of an account.
    Device(DeviceAuth),
    /// A library's own token (the internal library id).
    Library(i64),
}

impl Auth {
    /// The internal id of the library.
    pub fn library(&self) -> i64 {
        match self {
            Self::Device(device) => device.library,
            Self::Library(library) => *library,
        }
    }
}

/// A device token just issued.
#[derive(Debug)]
pub struct NewDevice {
    /// The internal library id.
    pub library: i64,
    /// The internal account id.
    pub account: i64,
    /// The public account id.
    pub account_id: AccountId,
    /// The public library id.
    pub library_id: AccountId,
    /// The device id.
    pub device: i64,
    /// The token (shown once, stored hashed).
    pub token: Secret,
}

/// The account a new library is created with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstAccount<'a> {
    /// An owner account of this name (a library of 0.27 and before, which sends no
    /// `first_device`).
    Owner(&'a str),
    /// An ordinary member account of this name, without a password, with a device for
    /// the library's computer (V3 Phase 53.4: the admin who registers chose the
    /// computer as their device).
    Member(&'a str),
    /// None: the admin who registers is invited like anyone else.
    None,
}

impl<'a> From<&'a str> for FirstAccount<'a> {
    fn from(name: &'a str) -> Self {
        Self::Owner(name)
    }
}

/// A library just created with its first account.
#[derive(Debug)]
pub struct NewLibrary {
    /// The internal library id.
    pub library: i64,
    /// The public library id.
    pub library_id: AccountId,
    /// The library's token (shown once, stored hashed).
    pub token: Secret,
    /// The internal id of the first account, if one was made.
    pub owner: Option<i64>,
    /// The public id of the first account, if one was made.
    pub owner_id: Option<AccountId>,
    /// The device of the library's computer in a [`FirstAccount::Member`].
    pub device: Option<NewDevice>,
}

/// A device as the device list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// The device id.
    pub id: i64,
    /// The name, encrypted by the client with the account key.
    pub name: Option<Vec<u8>>,
    /// When it was added.
    pub created_at: i64,
    /// When it last made a request (to the hour).
    pub last_seen_at: i64,
}

/// The Argon2id parameters of a password (one lane).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kdf {
    /// Memory in KiB.
    pub memory_kib: u32,
    /// Iterations.
    pub iterations: u32,
}

impl From<&PasswordsConfig> for Kdf {
    fn from(config: &PasswordsConfig) -> Self {
        Self {
            memory_kib: config.memory_kib,
            iterations: config.iterations,
        }
    }
}

/// A password as the hub keeps it: what the browser derived from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Password {
    /// The SHA-256 of the login key.
    pub login_hash: [u8; 32],
    /// The salt ([`SALT_LEN`] bytes).
    pub salt: Vec<u8>,
    /// The parameters it was derived with.
    pub kdf: Kdf,
    /// The account's key bundle sealed under the wrapping key.
    pub bundle: Vec<u8>,
    /// The personal key generations the bundle holds, as the client says.
    pub generations: Vec<u32>,
}

/// The most generations a bundle or a recovery copy names (the slot list's limit).
pub const MAX_GENERATIONS: usize = shelfgauge_core::keys::MAX_SLOTS;

/// Generations as stored: `1,2`, empty for none.
fn generations_text(generations: &[u32]) -> String {
    let list: Vec<String> = generations.iter().map(u32::to_string).collect();
    list.join(",")
}

/// Generations as stored, read back (unreadable parts are left out).
fn parse_generations(text: &str) -> Vec<u32> {
    text.split(',').filter_map(|g| g.parse().ok()).collect()
}

/// The hub's copy of an account's key slots under its recovery code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    /// The SHA-256 of the code's recovery login.
    pub login_hash: [u8; 32],
    /// The key slots sealed under the code's wrapping key.
    pub sealed: Vec<u8>,
    /// The personal key generations it holds, as the client says.
    pub generations: Vec<u32>,
}

/// What `prelogin` answers: the salt and parameters to derive the login key with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prelogin {
    /// The salt ([`SALT_LEN`] bytes; a stable fake one for an unknown address).
    pub salt: Vec<u8>,
    /// The parameters.
    pub kdf: Kdf,
}

/// The last password change of an account, told to its devices on sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswordChange {
    /// When.
    pub at: i64,
    /// How: `device` (by a signed-in device), `reset` (a link from the library) or
    /// `library` (the owner's password set on the library's computer).
    pub via: String,
    /// The device that changed it (for `device`).
    pub device: Option<i64>,
}

/// What a library stores.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Usage {
    /// Bytes of its blobs and of its accounts' records.
    pub bytes: u64,
    /// Publications.
    pub publications: u64,
    /// Accounts, the owner's included.
    pub accounts: u64,
    /// Devices of its accounts.
    pub devices: u64,
    /// Records of its accounts, tombstones included.
    pub records: u64,
}

/// A publication of a library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationInfo {
    /// The id.
    pub id: PublicationId,
    /// When its first blob was uploaded.
    pub created_at: i64,
    /// When its manifest was last fetched (to the hour), else the creation time.
    pub last_opened_at: i64,
    /// The bytes of its blobs.
    pub bytes: u64,
    /// The number of its blobs.
    pub blobs: u64,
    /// Whether it is a copy shared with other libraries' people (V3 Phase 52).
    pub shared: bool,
    /// When a shared copy goes (`None` for the members' copies).
    pub expires_at: Option<i64>,
}

/// A record as stored and sent to clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The record's kind (`shelf_item`, `annotation`, `position`, `library_key`,
    /// `profile`).
    pub kind: String,
    /// The client's id of the record.
    pub id: String,
    /// The account's sequence number of its last change.
    pub seq: i64,
    /// The ciphertext; `None` for a deleted record.
    pub data: Option<Vec<u8>>,
    /// When the hub received the change.
    pub updated_at: i64,
}

/// One change pushed by a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordChange {
    /// The record's kind.
    pub kind: String,
    /// The record's id.
    pub id: String,
    /// The new ciphertext; `None` deletes the record.
    pub data: Option<Vec<u8>>,
    /// The newest sequence number of this record the client has seen (0: none): the
    /// change is refused when the record is newer here (V3 Phase 53.6). `None` applies
    /// it in any case.
    pub base: Option<i64>,
}

/// A library's own quotas; `None` takes the hub's value, `Some(0)` is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LibraryQuotas {
    /// Stored bytes.
    pub max_bytes: Option<u64>,
    /// Publications.
    pub max_publications: Option<u64>,
}

impl LibraryQuotas {
    /// The quotas in effect: these values over the hub's `defaults`.
    pub fn over(&self, defaults: &QuotasConfig) -> QuotasConfig {
        QuotasConfig {
            max_bytes: self.max_bytes.unwrap_or(defaults.max_bytes),
            max_publications: self.max_publications.unwrap_or(defaults.max_publications),
            max_devices: defaults.max_devices,
        }
    }

    /// Whether no value is set (the library uses the hub's quotas).
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The quota rules in force: the hub's `[quotas]`, and the cap of a library in
/// probation (`[libraries] probation_days`, `probation_max_bytes`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuotaRules {
    /// The hub's quotas.
    pub quotas: QuotasConfig,
    /// Days of probation (0 = none).
    pub probation_days: u32,
    /// The most bytes during probation (0 = the quota only).
    pub probation_max_bytes: u64,
}

impl QuotaRules {
    /// The rules of `config`.
    pub fn of(config: &HubConfig) -> Self {
        Self {
            quotas: config.quotas.clone(),
            probation_days: config.libraries.probation_days,
            probation_max_bytes: config.libraries.probation_max_bytes,
        }
    }
}

impl From<QuotasConfig> for QuotaRules {
    /// The quotas without probation.
    fn from(quotas: QuotasConfig) -> Self {
        Self {
            quotas,
            ..Self::default()
        }
    }
}

/// A library as `shelfgauge hub libraries` lists it (no handle, names or secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySummary {
    /// The internal id.
    pub id: i64,
    /// When it was created.
    pub created_at: i64,
    /// When its token or a device of its accounts last made a request.
    pub last_seen_at: i64,
    /// What it stores.
    pub usage: Usage,
    /// Its own quotas.
    pub quotas: LibraryQuotas,
    /// `active` or `suspended`.
    pub state: String,
    /// Its standing: probation, first use, the held handle.
    pub standing: Standing,
}

/// Where a library stands on its way from registration to being established (V3
/// Phase 44).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Standing {
    /// When it was created.
    pub created_at: i64,
    /// When its probation ends (or ended).
    pub probation_end: i64,
    /// Its first use: a sign-in on a device or its first publication.
    pub first_used_at: Option<i64>,
    /// Since when it is established (its handle, once retired, waits
    /// `handle_reuse_days`).
    pub established_at: Option<i64>,
    /// The UTC days its own token made a request.
    pub active_days: u32,
    /// The client network of its registration (kept during probation only).
    pub reg_network: Option<String>,
}

impl LibrarySummary {
    /// The limits in effect at `now` under `config`: its quotas (its own over the
    /// hub's, the bytes capped during probation) and its most accounts; what the hub
    /// enforces and the operator's commands show.
    pub fn limits(&self, config: &HubConfig, now: i64) -> (QuotasConfig, u64) {
        let mut quotas = self.quotas.over(&config.quotas);
        let limits = LibraryLimits::of(&self.quotas, config, self.standing.in_probation(now));
        quotas.max_bytes = limits.max_bytes;
        (quotas, limits.max_accounts)
    }
}

/// What a library may do on the hub, as its admin is told (V3 Phase 56.11): in
/// `GET /api/library/state` for one library, in `GET /api/info` before the registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LibraryLimits {
    /// The most stored bytes; 0 = no limit.
    pub max_bytes: u64,
    /// The most publications; 0 = no limit.
    pub max_publications: u64,
    /// The most accounts.
    pub max_accounts: u64,
    /// New member invites per UTC day; 0 = no limit.
    pub invites_per_day: u32,
    /// Whether its people may write to other libraries and ask them for their catalogs.
    pub writes_out: bool,
    /// Whether the hub lets it take requests and letters from other libraries (its own
    /// card decides too).
    pub takes_requests: bool,
}

impl LibraryLimits {
    /// The limits of a library with its `own` quotas under `config`, in probation or not.
    pub fn of(own: &LibraryQuotas, config: &HubConfig, in_probation: bool) -> Self {
        let quotas = own.over(&config.quotas);
        let libraries = &config.libraries;
        let (max_accounts, invites_per_day) = InviteRules::of(libraries).limits(in_probation);
        Self {
            max_bytes: if in_probation {
                probation_bytes(quotas.max_bytes, libraries.probation_max_bytes)
            } else {
                quotas.max_bytes
            },
            max_publications: quotas.max_publications,
            max_accounts,
            invites_per_day,
            writes_out: !in_probation,
            takes_requests: !in_probation,
        }
    }
}

impl Standing {
    /// Whether its handle can no longer be changed: it was used, or the operator
    /// established it (V3 Phase 54).
    pub fn handle_fixed(&self) -> bool {
        self.first_used_at.is_some() || self.established_at.is_some()
    }

    /// Whether it is in probation at `now`.
    pub fn in_probation(&self, now: i64) -> bool {
        now < self.probation_end
    }

    /// When it is deleted as unused (no first use, not established), with
    /// `unused_days` (0 = never).
    pub fn unused_delete_at(&self, unused_days: u32) -> Option<i64> {
        (unused_days > 0 && self.first_used_at.is_none() && self.established_at.is_none())
            .then(|| self.created_at + i64::from(unused_days) * DAY)
    }
}

/// The SQL of a library's probation end (`l` its row, `days` the parameter with the
/// setting): the end the operator set, else `days` after its creation. With 0 days the
/// hub has no probation, whatever was set by hand: it ended when it began. Everything
/// that asks about probation goes by this end (V3 Phase 56.11).
pub(super) fn probation_end_sql(days: &str) -> String {
    format!(
        "CASE WHEN {days} = 0 THEN l.created_at
              ELSE coalesce(l.probation_until, l.created_at + {days} * 86400) END"
    )
}

/// The standing of `library` under `config`.
pub fn standing(
    conn: &Connection,
    library: i64,
    config: &LibrariesConfig,
) -> Result<Option<Standing>, HubError> {
    let sql = format!(
        "SELECT l.created_at, {}, l.first_used_at, l.established_at, l.active_days,
                l.reg_network
         FROM libraries l WHERE l.id = ?1",
        probation_end_sql("?2")
    );
    Ok(conn
        .prepare_cached(&sql)?
        .query_row(params![library, config.probation_days], |r| {
            Ok(Standing {
                created_at: r.get(0)?,
                probation_end: r.get(1)?,
                first_used_at: r.get(2)?,
                established_at: r.get(3)?,
                active_days: r.get::<_, i64>(4)?.max(0) as u32,
                reg_network: r.get(5)?,
            })
        })
        .optional()?)
}

/// Marks the first use of `library` (a sign-in on a device, a publication) at `now`,
/// once.
fn mark_first_use(conn: &Connection, library: i64, now: i64) -> Result<(), HubError> {
    conn.prepare_cached(
        "UPDATE libraries SET first_used_at = ?2 WHERE id = ?1 AND first_used_at IS NULL",
    )?
    .execute(params![library, now])?;
    Ok(())
}

/// An account as its library lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberInfo {
    /// The public id.
    pub id: AccountId,
    /// The name part of the address.
    pub name: String,
    /// The role.
    pub role: Role,
    /// Whether it has a password.
    pub has_password: bool,
    /// Its devices.
    pub devices: u64,
    /// When one of its devices last made a request (to the hour).
    pub last_seen_at: Option<i64>,
    /// When it was created.
    pub created_at: i64,
    /// The member invite that created it.
    pub invite_id: Option<AccountId>,
    /// When any of its devices last made a request (what expiry counts).
    pub active_at: i64,
    /// When the admin's deletion takes effect, if it is pending.
    pub delete_at: Option<i64>,
}

/// What a member invite shows before it is spent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvitePreview {
    /// The library's handle.
    pub handle: String,
    /// The name of the account whose password it resets; `None` for a new account.
    pub name: Option<String>,
    /// The library's payload, sealed under the invite's one-time key.
    pub payload: Vec<u8>,
    /// When it expires.
    pub expires_at: i64,
}

/// What redeeming a member invite sends.
#[derive(Debug, Clone)]
pub struct Redeem<'a> {
    /// The chosen name (normalized) for a new account; ignored for a reset.
    pub name: Option<&'a str>,
    /// The new password.
    pub password: &'a Password,
    /// The encrypted device name.
    pub device_name: Option<&'a [u8]>,
    /// A device of the account to remove first (at the device limit).
    pub remove_device: Option<i64>,
}

/// Whether two hashes are equal, in constant time.
pub(super) fn same_hash(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The SHA-256 of a login key.
pub fn login_hash(login_key: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(login_key).into()
}

/// Stores a new hub invite code valid for `days`.
pub fn create_hub_invite(conn: &Connection, days: u32, now: i64) -> Result<Secret, HubError> {
    let code = Secret::generate()?;
    conn.execute("DELETE FROM hub_invites WHERE expires_at <= ?1", [now])?;
    conn.execute(
        "INSERT INTO hub_invites (code_hash, created_at, expires_at) VALUES (?1, ?2, ?3)",
        params![code.hash(), now, now + i64::from(days) * DAY],
    )?;
    Ok(code)
}

/// Who asks for a new library: an invite code, the client's address (its key of the
/// public budget: an IPv6 address already cut to its /64) and the answer to a
/// proof-of-work challenge.
#[derive(Debug, Clone, Copy, Default)]
pub struct Registrant<'a> {
    /// The hub invite code.
    pub invite: Option<&'a Secret>,
    /// The client's address (`None`: unknown, behind an unlisted proxy).
    pub client: Option<std::net::IpAddr>,
    /// The challenge and its nonces.
    pub proof: Option<(&'a [u8], &'a [u64])>,
}

/// How long registration pauses at `now`, if it does: the operator's pause, or the
/// last hour's new libraries at `new_libraries_per_hour` (with open registration).
pub fn registration_pause(
    conn: &Connection,
    config: &LibrariesConfig,
    now: i64,
) -> Result<Option<i64>, HubError> {
    let until: Option<i64> = conn
        .query_row(
            "SELECT until FROM registration_pause WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(until) = until.filter(|until| *until > now) {
        return Ok(Some(until - now));
    }
    let limit = config.new_libraries_per_hour;
    if config.registration != Registration::Open || limit == 0 {
        return Ok(None);
    }
    let hour = now - 3600;
    let count = registrations_since(conn, hour)?;
    if count < u64::from(limit) {
        return Ok(None);
    }
    // When enough of the hour's registrations are an hour old.
    let freed: Option<i64> = conn
        .query_row(
            "SELECT at FROM registrations WHERE at > ?1 ORDER BY at LIMIT 1 OFFSET ?2",
            params![hour, (count - u64::from(limit)) as i64],
            |r| r.get(0),
        )
        .optional()?;
    Ok(Some(freed.map_or(3600, |at| at + 3600 - now).max(1)))
}

/// The libraries created after `since`, deleted ones included.
pub fn registrations_since(conn: &Connection, since: i64) -> Result<u64, HubError> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM registrations WHERE at > ?1",
        [since],
        |r| r.get(0),
    )?;
    Ok(count as u64)
}

/// The bits of a new challenge at `now`: `registration_pow`, one more when the last
/// hour's new libraries reached half of `new_libraries_per_hour`, two at three
/// quarters (decision 2); 0 without open registration or proof of work.
pub fn challenge_bits(
    conn: &Connection,
    config: &LibrariesConfig,
    now: i64,
) -> Result<u8, HubError> {
    let base = config.registration_pow;
    if config.registration != Registration::Open || base == 0 {
        return Ok(0);
    }
    let limit = u64::from(config.new_libraries_per_hour);
    if limit == 0 {
        return Ok(base);
    }
    let count = registrations_since(conn, now - 3600)?;
    let extra = if count * 4 >= limit * 3 {
        2
    } else if count * 2 >= limit {
        1
    } else {
        0
    };
    Ok(base + extra)
}

/// A new proof-of-work challenge at `now` and its bits (none without open
/// registration or proof of work); refused while registration is closed or pauses.
pub fn registration_challenge(
    conn: &Connection,
    config: &LibrariesConfig,
    now: i64,
) -> Result<Option<(Vec<u8>, u8)>, HubError> {
    if config.registration == Registration::Closed {
        return Err(HubError::RegistrationClosed);
    }
    if let Some(wait) = registration_pause(conn, config, now)? {
        return Err(HubError::RegistrationPaused(
            std::time::Duration::from_secs(wait as u64),
        ));
    }
    let bits = challenge_bits(conn, config, now)?;
    if bits == 0 {
        return Ok(None);
    }
    let challenge = super::registration::issue(&hub_key(conn)?, bits, now)?;
    Ok(Some((challenge, bits)))
}

/// Pauses registration until `until` (`None`: lifts the pause).
pub fn set_registration_pause(conn: &Connection, until: Option<i64>) -> Result<(), HubError> {
    match until {
        Some(until) => conn.execute(
            "INSERT INTO registration_pause (id, until) VALUES (1, ?1)
             ON CONFLICT (id) DO UPDATE SET until = excluded.until",
            [until],
        )?,
        None => conn.execute("DELETE FROM registration_pause", [])?,
    };
    Ok(())
}

/// Until when the operator paused registration, if the pause lasts at `now`.
pub fn registration_paused_until(conn: &Connection, now: i64) -> Result<Option<i64>, HubError> {
    Ok(conn
        .query_row(
            "SELECT until FROM registration_pause WHERE id = 1 AND until > ?1",
            [now],
            |r| r.get(0),
        )
        .optional()?)
}

/// Pauses all outward mail until `until` (`None`: lifts the pause; V3 Phase 56).
pub fn set_mail_pause(conn: &Connection, until: Option<i64>) -> Result<(), HubError> {
    match until {
        Some(until) => conn.execute(
            "INSERT INTO mail_pause (id, until) VALUES (1, ?1)
             ON CONFLICT (id) DO UPDATE SET until = excluded.until",
            [until],
        )?,
        None => conn.execute("DELETE FROM mail_pause", [])?,
    };
    Ok(())
}

/// Until when the operator paused outward mail, if the pause lasts at `now`.
pub fn mail_paused_until(conn: &Connection, now: i64) -> Result<Option<i64>, HubError> {
    Ok(conn
        .query_row(
            "SELECT until FROM mail_pause WHERE id = 1 AND until > ?1",
            [now],
            |r| r.get(0),
        )
        .optional()?)
}

/// Refuses outward mail while the operator pauses it (`MailPaused` with the time
/// left).
pub fn check_mail_pause(conn: &Connection, now: i64) -> Result<(), HubError> {
    match mail_paused_until(conn, now)? {
        Some(until) => Err(HubError::MailPaused(std::time::Duration::from_secs(
            (until - now).max(1) as u64,
        ))),
        None => Ok(()),
    }
}

/// The networks of the deny list (stored forms), sorted.
pub fn denied_networks(conn: &Connection) -> Result<Vec<String>, HubError> {
    let mut stmt = conn.prepare("SELECT network FROM denied_networks ORDER BY network")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Adds `network` (a stored form) to the deny list; returns whether it was new.
pub fn deny_network(conn: &Connection, network: &str, now: i64) -> Result<bool, HubError> {
    Ok(conn.execute(
        "INSERT OR IGNORE INTO denied_networks (network, added_at) VALUES (?1, ?2)",
        params![network, now],
    )? > 0)
}

/// Removes `network` from the deny list; returns whether it was there.
pub fn allow_network(conn: &Connection, network: &str) -> Result<bool, HubError> {
    Ok(conn.execute("DELETE FROM denied_networks WHERE network = ?1", [network])? > 0)
}

/// Creates a library with the `handle` and its owner account `owner_name` (both
/// normalized) for `registrant`: checks the registration rule (closed; a hub invite
/// code is used up; with open registration the deny list, the pause and the proof of
/// work, whose challenge is spent), `max_libraries` and the handle (taken, looking
/// like a taken or a retired one).
pub fn create_library<'a>(
    conn: &mut Connection,
    config: &LibrariesConfig,
    registrant: Registrant<'_>,
    handle: &str,
    first: impl Into<FirstAccount<'a>>,
    now: i64,
) -> Result<NewLibrary, HubError> {
    let first = first.into();
    let tx = conn.transaction()?;
    let invite = registrant.invite;
    if config.registration == Registration::Closed {
        return Err(HubError::RegistrationClosed);
    }
    if config.registration == Registration::Open {
        if let Some(client) = registrant.client
            && super::registration::is_denied(client, &denied_networks(&tx)?)
        {
            return Err(HubError::RegistrationDenied);
        }
        if let Some(wait) = registration_pause(&tx, config, now)? {
            return Err(HubError::RegistrationPaused(
                std::time::Duration::from_secs(wait as u64),
            ));
        }
        if config.registration_pow > 0 {
            let (challenge, nonces) = registrant.proof.ok_or(HubError::InvalidProof)?;
            let expires_at = super::registration::verify(&hub_key(&tx)?, challenge, nonces, now)?;
            tx.execute("DELETE FROM spent_challenges WHERE expires_at <= ?1", [now])?;
            use sha2::Digest as _;
            let hash: [u8; 32] = sha2::Sha256::digest(challenge).into();
            let spent = tx.execute(
                "INSERT OR IGNORE INTO spent_challenges (hash, expires_at) VALUES (?1, ?2)",
                params![hash, expires_at],
            )?;
            if spent == 0 {
                return Err(HubError::InvalidProof);
            }
        }
    }
    if config.registration == Registration::Invite {
        let used = match invite {
            Some(code) => tx.execute(
                "DELETE FROM hub_invites WHERE code_hash = ?1 AND expires_at > ?2",
                params![code.hash(), now],
            )?,
            None => 0,
        };
        if used == 0 {
            return Err(HubError::InviteRequired);
        }
    }
    if config.max_libraries > 0 {
        let count: i64 = tx.query_row("SELECT count(*) FROM libraries", [], |r| r.get(0))?;
        if count as u64 >= config.max_libraries {
            return Err(HubError::Quota("libraries"));
        }
    }
    if handle_taken(&tx, handle, None)? {
        return Err(HubError::HandleTaken);
    }
    let library_id = AccountId::generate()?;
    let token = Secret::generate()?;
    let network = registrant.client.map(super::registration::network);
    tx.execute(
        concat!(
            "INSERT INTO libraries
               (id, public_id, handle, handle_skeleton, token_hash, created_at,
                last_seen_at, reg_network)
             VALUES (",
            next_id!("libraries"),
            ", ?1, ?2, ?3, ?4, ?5, ?5, ?6)"
        ),
        params![
            library_id.as_bytes(),
            handle,
            handle_skeleton(handle),
            token.hash(),
            now,
            network
        ],
    )?;
    let library = tx.last_insert_rowid();
    tx.execute("DELETE FROM registrations WHERE at <= ?1", [now - DAY])?;
    tx.execute("INSERT INTO registrations (at) VALUES (?1)", [now])?;
    let (name, role) = match first {
        FirstAccount::Owner(name) => (Some(name), "owner"),
        FirstAccount::Member(name) => (Some(name), "reader"),
        FirstAccount::None => (None, "reader"),
    };
    let (mut owner, mut owner_id, mut device) = (None, None, None);
    if let Some(name) = name {
        let id = AccountId::generate()?;
        tx.execute(
            concat!(
                "INSERT INTO accounts (id, library_id, public_id, name, role, created_at,
                                       last_seen_at)
                 VALUES (",
                next_id!("accounts"),
                ", ?1, ?2, ?3, ?4, ?5, ?5)"
            ),
            params![library, id.as_bytes(), name, role, now],
        )?;
        let account = tx.last_insert_rowid();
        if matches!(first, FirstAccount::Member(_)) {
            // The library's computer is no first use of the library (V3 Phase 44).
            device = Some(insert_device_unmarked(&tx, account, None, now)?);
        }
        (owner, owner_id) = (Some(account), Some(id));
    }
    tx.commit()?;
    Ok(NewLibrary {
        library,
        library_id,
        token,
        owner,
        owner_id,
        device,
    })
}

/// Makes the owner account of `library` an ordinary member account (V3 Phase 53.4: a
/// library of 0.27 that was upgraded asks once it signs in as a device of that
/// account); answers whether there was one.
pub fn release_owner(conn: &Connection, library: i64) -> Result<bool, HubError> {
    Ok(conn.execute(
        "UPDATE accounts SET role = 'reader' WHERE library_id = ?1 AND role = 'owner'",
        [library],
    )? > 0)
}

/// Whether `account` has a password.
pub fn has_password(conn: &Connection, account: i64) -> Result<bool, HubError> {
    Ok(conn
        .prepare_cached("SELECT login_hash IS NOT NULL FROM accounts WHERE id = ?1")?
        .query_row([account], |r| r.get(0))
        .optional()?
        .unwrap_or(false))
}

/// Whether `handle` is taken: exactly, or by its skeleton, by a library other than
/// `except`, or by a retired handle (V3 S12, S17).
fn handle_taken(conn: &Connection, handle: &str, except: Option<i64>) -> Result<bool, HubError> {
    let skeleton = handle_skeleton(handle);
    Ok(conn
        .query_row(
            "SELECT 1 FROM libraries
             WHERE (handle = ?1 OR handle_skeleton = ?2) AND id IS NOT ?3
             UNION ALL
             SELECT 1 FROM retired_handles WHERE handle = ?1 OR skeleton = ?2
             LIMIT 1",
            params![handle, skeleton, except],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Changes the handle of `library` (normalized) before its first use, to correct it;
/// the old one is free at once, and its days online count from 0 again (a change to the
/// same handle changes nothing). Refused once the library was used or established (V3
/// Phase 54).
pub fn set_handle(conn: &Connection, library: i64, handle: &str) -> Result<(), HubError> {
    let (current, fixed): (String, bool) = conn.query_row(
        "SELECT handle, established_at IS NOT NULL OR first_used_at IS NOT NULL
         FROM libraries WHERE id = ?1",
        [library],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if current == handle {
        return Ok(());
    }
    if fixed {
        return Err(HubError::HandleHeld);
    }
    if handle_taken(conn, handle, Some(library))? {
        return Err(HubError::HandleTaken);
    }
    // The days online count again from the new handle (V3 Phase 44.1, decision 7):
    // being established costs `established_active_days` online days after it was
    // chosen, so a library kept online under a throwaway handle cannot take a wanted
    // one the day before it is established.
    conn.execute(
        "UPDATE libraries SET handle = ?2, handle_skeleton = ?3, active_days = 0,
                              last_active_day = NULL
         WHERE id = ?1",
        params![library, handle, handle_skeleton(handle)],
    )?;
    // The card names the handle (V3 Phase 48): the library signs it again.
    conn.execute("DELETE FROM library_cards WHERE library_id = ?1", [library])?;
    Ok(())
}

/// A device token's row in [`authenticate`]: device, account, its last call, library,
/// role, the account's last call, read only (suspended), being deleted.
type DeviceRow = (i64, i64, i64, i64, String, i64, bool, bool);

/// What a bearer token authenticates, if anything: a device (its account and library
/// seen) or a library (its token seen), at most hourly; the "seen" marks written at
/// once ([`authenticate_seen`] leaves them to the caller; the serving hub uses that).
#[cfg(test)]
pub fn authenticate(
    conn: &Connection,
    token: &Secret,
    now: i64,
) -> Result<Option<Authenticated>, HubError> {
    let (found, seen) = authenticate_seen(conn, token, now)?;
    write_seen(conn, &seen)?;
    Ok(found)
}

/// What a bearer token authenticates, reading only (Phase A, decision 5): the marks
/// of a call it makes (`last_seen_at` of the device, its account or the library at
/// most hourly, the library's day online once a day) come back as a [`SeenBatch`] for
/// the caller to write later ([`write_seen`]), so a request that only reads writes
/// nothing.
pub fn authenticate_seen(
    conn: &Connection,
    token: &Secret,
    now: i64,
) -> Result<(Option<Authenticated>, SeenBatch), HubError> {
    let hash = token.hash();
    let mut seen = SeenBatch::default();
    let device: Option<DeviceRow> = conn
        .prepare_cached(
            "SELECT d.id, d.account_id, d.last_seen_at, a.library_id, a.role, a.last_seen_at,
                    a.state <> 'active' OR l.state <> 'active', a.delete_at IS NOT NULL
             FROM devices d JOIN accounts a ON a.id = d.account_id
                            JOIN libraries l ON l.id = a.library_id
             WHERE d.token_hash = ?1",
        )?
        .query_row([hash], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })
        .optional()?;
    if let Some((device, account, last, library, role, account_last, read_only, deleting)) = device
    {
        if now - last >= SEEN_INTERVAL {
            seen.devices.insert(device, now);
        }
        if now - account_last >= SEEN_INTERVAL {
            seen.accounts.insert(account, now);
        }
        let found = Authenticated {
            auth: Auth::Device(DeviceAuth {
                library,
                account,
                device,
                role: Role::parse(&role),
            }),
            read_only,
            deleting,
        };
        return Ok((Some(found), seen));
    }
    let library: Option<(i64, i64, bool, Option<i64>)> = conn
        .prepare_cached(
            "SELECT id, last_seen_at, state <> 'active', last_active_day
             FROM libraries WHERE token_hash = ?1",
        )?
        .query_row([hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let Some((library, last, read_only, last_day)) = library else {
        return Ok((None, seen));
    };
    if now - last >= SEEN_INTERVAL {
        seen.libraries.insert(library, now);
    }
    // A day online (decision 12): counted once per UTC day, by the library's own
    // token only.
    let today = now.div_euclid(DAY);
    if last_day.is_none_or(|day| day < today) {
        seen.active_days.insert((library, today));
    }
    let found = Authenticated {
        auth: Auth::Library(library),
        read_only,
        deleting: false,
    };
    Ok((Some(found), seen))
}

/// The marks of calls that read (Phase A, decision 5), kept in memory and written in
/// one transaction once a minute ([`write_seen`]): `last_seen_at` of devices,
/// accounts and libraries, the libraries' day online and the publications'
/// `last_opened_at`, each by internal id with its time (the day for a day online).
/// A crash loses at most the marks since the last write; expiry counts in days.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeenBatch {
    /// Devices seen, with when.
    pub devices: std::collections::HashMap<i64, i64>,
    /// Accounts seen, with when.
    pub accounts: std::collections::HashMap<i64, i64>,
    /// Libraries whose token was seen, with when.
    pub libraries: std::collections::HashMap<i64, i64>,
    /// Libraries online on a UTC day (Unix seconds / 86 400), as `(library, day)`:
    /// two days of one library between two writes are both counted.
    pub active_days: std::collections::HashSet<(i64, i64)>,
    /// Publications opened (their manifest fetched), with when.
    pub publications: std::collections::HashMap<i64, i64>,
}

impl SeenBatch {
    /// Whether there is nothing to write.
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
            && self.accounts.is_empty()
            && self.libraries.is_empty()
            && self.active_days.is_empty()
            && self.publications.is_empty()
    }

    /// Adds `other`'s marks, keeping the later time of each.
    pub fn merge(&mut self, other: SeenBatch) {
        let later = |into: &mut std::collections::HashMap<i64, i64>, from| {
            for (id, at) in from {
                let entry = into.entry(id).or_insert(at);
                *entry = (*entry).max(at);
            }
        };
        later(&mut self.devices, other.devices);
        later(&mut self.accounts, other.accounts);
        later(&mut self.libraries, other.libraries);
        self.active_days.extend(other.active_days);
        later(&mut self.publications, other.publications);
    }
}

/// Writes the marks of `seen` in one transaction (or in the caller's): a time never
/// goes back, a day online is counted once (a mark of a day already counted, or of a
/// row since deleted, changes nothing).
pub fn write_seen(conn: &Connection, seen: &SeenBatch) -> Result<(), HubError> {
    if seen.is_empty() {
        return Ok(());
    }
    // Inside the caller's transaction, if there is one.
    let tx = match conn.is_autocommit() {
        true => Some(conn.unchecked_transaction()?),
        false => None,
    };
    let set = |sql: &str, rows: &std::collections::HashMap<i64, i64>| -> Result<(), HubError> {
        let mut stmt = conn.prepare_cached(sql)?;
        for (id, at) in rows {
            stmt.execute(params![id, at])?;
        }
        Ok(())
    };
    set(
        "UPDATE devices SET last_seen_at = max(last_seen_at, ?2) WHERE id = ?1",
        &seen.devices,
    )?;
    set(
        "UPDATE accounts SET last_seen_at = max(last_seen_at, ?2) WHERE id = ?1",
        &seen.accounts,
    )?;
    set(
        "UPDATE libraries SET last_seen_at = max(last_seen_at, ?2) WHERE id = ?1",
        &seen.libraries,
    )?;
    let mut days: Vec<_> = seen.active_days.iter().copied().collect();
    days.sort_unstable_by_key(|&(library, day)| (day, library));
    let mut stmt = conn.prepare_cached(
        "UPDATE libraries SET active_days = active_days + 1, last_active_day = ?2
         WHERE id = ?1 AND (last_active_day IS NULL OR last_active_day < ?2)",
    )?;
    for (library, day) in days {
        stmt.execute(params![library, day])?;
    }
    drop(stmt);
    set(
        "UPDATE publications SET last_opened_at = max(last_opened_at, ?2) WHERE id = ?1",
        &seen.publications,
    )?;
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(())
}

/// What a token authenticates, and whether the operator made it read only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Authenticated {
    /// The device or library.
    pub auth: Auth,
    /// Whether its library (or a device's account) is suspended: only reading, signing
    /// in and looking after its devices and password are allowed.
    pub read_only: bool,
    /// Whether the admin deleted a device's account and the deletion is pending: read
    /// only as when suspended, and leaving the library is allowed too.
    pub deleting: bool,
}

/// Whether the account `account` is suspended (or its library is).
pub fn account_suspended(conn: &Connection, account: i64) -> Result<bool, HubError> {
    Ok(conn
        .prepare_cached(
            "SELECT a.state <> 'active' OR l.state <> 'active'
             FROM accounts a JOIN libraries l ON l.id = a.library_id WHERE a.id = ?1",
        )?
        .query_row([account], |r| r.get(0))
        .optional()?
        .unwrap_or(false))
}

/// What the operator suspended for a request of `library` (and a device's `account`):
/// `Some("library")`, `Some("account")` or `None`.
pub fn suspension(
    conn: &Connection,
    library: i64,
    account: Option<i64>,
) -> Result<Option<&'static str>, HubError> {
    if library_suspended(conn, library)? {
        return Ok(Some("library"));
    }
    match account {
        Some(account) if account_suspended(conn, account)? => Ok(Some("account")),
        _ => Ok(None),
    }
}

/// Whether the library `library` is suspended.
pub fn library_suspended(conn: &Connection, library: i64) -> Result<bool, HubError> {
    Ok(conn
        .prepare_cached("SELECT state <> 'active' FROM libraries WHERE id = ?1")?
        .query_row([library], |r| r.get(0))
        .optional()?
        .unwrap_or(false))
}

/// Sets the state of the library `library` (`active` or `suspended`); returns whether
/// it changed.
pub fn set_library_state(conn: &Connection, library: i64, state: &str) -> Result<bool, HubError> {
    Ok(conn.execute(
        "UPDATE libraries SET state = ?2 WHERE id = ?1 AND state <> ?2",
        params![library, state],
    )? > 0)
}

/// Sets the state of the account `account` (`active` or `suspended`); returns whether
/// it changed.
pub fn set_account_state(conn: &Connection, account: i64, state: &str) -> Result<bool, HubError> {
    Ok(conn.execute(
        "UPDATE accounts SET state = ?2 WHERE id = ?1 AND state <> ?2",
        params![account, state],
    )? > 0)
}

/// An account as the operator finds it by its address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountInfo {
    /// The internal id.
    pub id: i64,
    /// The public id.
    pub public_id: AccountId,
    /// The internal id of its library.
    pub library: i64,
    /// Its role.
    pub role: Role,
    /// `active`, `suspended` or `deleting`.
    pub state: String,
}

/// The account `name` of the library with `handle` (normalized), if there is one.
pub fn account_by_address(
    conn: &Connection,
    name: &str,
    handle: &str,
) -> Result<Option<AccountInfo>, HubError> {
    let row: Option<(i64, [u8; 16], i64, String, String)> = conn
        .query_row(
            "SELECT a.id, a.public_id, a.library_id, a.role, a.state
             FROM accounts a JOIN libraries l ON l.id = a.library_id
             WHERE l.handle = ?1 AND a.name = ?2",
            params![handle, name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    Ok(
        row.map(|(id, public_id, library, role, state)| AccountInfo {
            id,
            public_id: AccountId::new(public_id),
            library,
            role: Role::parse(&role),
            state,
        }),
    )
}

/// The public id and handle of `library`.
pub fn library_ids(conn: &Connection, library: i64) -> Result<(AccountId, String), HubError> {
    let (id, handle): ([u8; 16], String) = conn
        .prepare_cached("SELECT public_id, handle FROM libraries WHERE id = ?1")?
        .query_row([library], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok((AccountId::new(id), handle))
}

/// The public id, name and role of `account`.
pub fn account_ids(conn: &Connection, account: i64) -> Result<(AccountId, String, Role), HubError> {
    let (id, name, role): ([u8; 16], String, String) = conn
        .prepare_cached("SELECT public_id, name, role FROM accounts WHERE id = ?1")?
        .query_row([account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok((AccountId::new(id), name, Role::parse(&role)))
}

/// The internal id of the account `id` of `library`; `NotFound` for an account of
/// another library.
pub fn library_account(conn: &Connection, library: i64, id: &AccountId) -> Result<i64, HubError> {
    conn.query_row(
        "SELECT id FROM accounts WHERE public_id = ?1 AND library_id = ?2",
        params![id.as_bytes(), library],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(HubError::NotFound)
}

/// The internal id of the owner account of `library` ([`HubError::NotFound`] when it
/// has none: a library of 0.28 or later, or one whose owner was released).
pub fn owner_account(conn: &Connection, library: i64) -> Result<i64, HubError> {
    owner_account_opt(conn, library)?.ok_or(HubError::NotFound)
}

/// The internal id of the owner account of `library`, if it has one (a library of 0.27
/// and before, until it asks to release it, V3 Phase 53.4).
pub fn owner_account_opt(conn: &Connection, library: i64) -> Result<Option<i64>, HubError> {
    Ok(conn
        .prepare_cached("SELECT id FROM accounts WHERE library_id = ?1 AND role = 'owner'")?
        .query_row([library], |r| r.get(0))
        .optional()?)
}

/// The accounts of `library`, the owner first, then by age.
pub fn members(conn: &Connection, library: i64) -> Result<Vec<MemberInfo>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT a.public_id, a.name, a.role, a.login_hash IS NOT NULL,
                (SELECT count(*) FROM devices WHERE account_id = a.id),
                (SELECT max(last_seen_at) FROM devices WHERE account_id = a.id),
                a.created_at, a.invite_id, a.last_seen_at, a.delete_at
         FROM accounts a WHERE a.library_id = ?1
         ORDER BY a.role = 'reader', a.id",
    )?;
    let rows = stmt.query_map([library], |r| {
        Ok(MemberInfo {
            id: AccountId::new(r.get(0)?),
            name: r.get(1)?,
            role: Role::parse(&r.get::<_, String>(2)?),
            has_password: r.get(3)?,
            devices: r.get::<_, i64>(4)? as u64,
            last_seen_at: r.get(5)?,
            created_at: r.get(6)?,
            invite_id: r.get::<_, Option<[u8; 16]>>(7)?.map(AccountId::new),
            active_at: r.get(8)?,
            delete_at: r.get(9)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Deletes the accounts `ids` and holds their names from `now` on (V3 Phase 54): the
/// one way a member account ends apart from its whole library. The caller's
/// transaction keeps both together.
fn end_accounts(conn: &Connection, ids: &[i64], now: i64) -> Result<(), HubError> {
    let mut hold = conn.prepare_cached(
        "INSERT OR REPLACE INTO held_names (library_id, name, account, held_at)
         SELECT library_id, name, public_id, ?2 FROM accounts WHERE id = ?1",
    )?;
    let mut delete = conn.prepare_cached("DELETE FROM accounts WHERE id = ?1")?;
    for id in ids {
        hold.execute(params![id, now])?;
        delete.execute([id])?;
    }
    Ok(())
}

/// A name of a deleted account that nobody in the library may take yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldName {
    /// The name.
    pub name: String,
    /// Since when (the account's end).
    pub held_at: i64,
}

/// The most held names [`held_names`] lists.
const MAX_HELD_LISTED: i64 = 100;

/// The held names of `library`, newest first (at most 100).
pub fn held_names(conn: &Connection, library: i64) -> Result<Vec<HeldName>, HubError> {
    let mut stmt = conn.prepare_cached(
        "SELECT name, held_at FROM held_names WHERE library_id = ?1
         ORDER BY held_at DESC, name LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![library, MAX_HELD_LISTED], |r| {
        Ok(HeldName {
            name: r.get(0)?,
            held_at: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Whether the address of the library `handle`, or of the person `name` in it, was
/// someone's who is gone and is still held.
pub fn address_held(conn: &Connection, handle: &str, name: Option<&str>) -> Result<bool, HubError> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM retired_handles WHERE handle = ?1
             UNION ALL
             SELECT 1 FROM held_names h JOIN libraries l ON l.id = h.library_id
             WHERE l.handle = ?1 AND l.state = 'active' AND h.name = ?2
             LIMIT 1",
        )?
        .query_row(params![handle, name], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Deletes the reader account `account` with its devices and records and holds its
/// name from `now` on; the owner account ends only with its library.
pub fn delete_account(conn: &Connection, account: i64, now: i64) -> Result<(), HubError> {
    let (_, _, role) = account_ids(conn, account)?;
    if role == Role::Owner {
        return Err(HubError::Forbidden(
            "the owner account ends only with its library",
        ));
    }
    let tx = conn.unchecked_transaction()?;
    end_accounts(&tx, &[account], now)?;
    tx.commit()?;
    Ok(())
}

/// Removes every device of `account`; returns how many.
pub fn remove_all_devices(conn: &Connection, account: i64) -> Result<usize, HubError> {
    Ok(conn.execute("DELETE FROM devices WHERE account_id = ?1", [account])?)
}

/// The limits of a library's new member invites: `[libraries] max_members`, and
/// during probation `probation_max_members`; invites per UTC day in and after
/// probation (0 = no limit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InviteRules {
    /// The most accounts (at most [`MAX_LIBRARY_ACCOUNTS`]).
    pub max_members: u64,
    /// Days of probation (0 = none).
    pub probation_days: u32,
    /// The most accounts during probation.
    pub probation_max_members: u64,
    /// New member invites per day during probation.
    pub probation_invites_per_day: u32,
    /// New member invites per day after probation.
    pub invites_per_day: u32,
}

impl InviteRules {
    /// The rules of `config`.
    pub fn of(config: &LibrariesConfig) -> Self {
        Self {
            max_members: config.max_members,
            probation_days: config.probation_days,
            probation_max_members: config.probation_max_members,
            probation_invites_per_day: config.probation_invites_per_day,
            invites_per_day: config.invites_per_day,
        }
    }

    /// Only `max_members`, no probation and no daily limit.
    #[cfg(test)]
    pub fn members(max_members: u64) -> Self {
        Self {
            max_members,
            probation_days: 0,
            probation_max_members: max_members,
            probation_invites_per_day: 0,
            invites_per_day: 0,
        }
    }

    /// The most accounts and invites per day of a library in probation or not.
    pub fn limits(&self, in_probation: bool) -> (u64, u32) {
        if in_probation {
            (
                self.max_members.min(self.probation_max_members),
                self.probation_invites_per_day,
            )
        } else {
            (self.max_members, self.invites_per_day)
        }
    }
}

/// Stores a member invite of `library`: for a new account (`account` is `None`;
/// refused when the accounts and pending invites of new people reach the most
/// accounts of `rules`, at most [`MAX_LIBRARY_ACCOUNTS`], or the library created as
/// many such invites this UTC day as `rules` allow) or a password reset of the reader
/// account `account` (not limited per day). Returns the secret, the invite's public
/// id and its expiry.
pub fn create_member_invite(
    conn: &Connection,
    library: i64,
    account: Option<i64>,
    payload: &[u8],
    days: u32,
    rules: &InviteRules,
    now: i64,
) -> Result<(Secret, AccountId, i64), HubError> {
    conn.execute("DELETE FROM member_invites WHERE expires_at <= ?1", [now])?;
    match account {
        None => {
            let sql = format!(
                "SELECT {}, l.invites_day, l.invites_count FROM libraries l WHERE l.id = ?1",
                probation_end_sql("?2")
            );
            let (probation_end, day, count): (i64, Option<i64>, i64) =
                conn.query_row(&sql, params![library, rules.probation_days], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            let (max_accounts, per_day) = rules.limits(now < probation_end);
            let today = now.div_euclid(DAY);
            let count = if day == Some(today) { count } else { 0 };
            if per_day > 0 && count >= i64::from(per_day) {
                let wait = (today + 1) * DAY - now;
                return Err(HubError::InviteLimit(std::time::Duration::from_secs(
                    wait as u64,
                )));
            }
            let taken: i64 = conn.query_row(
                "SELECT (SELECT count(*) FROM accounts WHERE library_id = ?1)
                      + (SELECT count(*) FROM member_invites
                         WHERE library_id = ?1 AND account_id IS NULL)",
                [library],
                |r| r.get(0),
            )?;
            if taken as u64 >= max_accounts.min(MAX_LIBRARY_ACCOUNTS) {
                return Err(HubError::Quota("accounts"));
            }
            conn.execute(
                "UPDATE libraries SET invites_day = ?2, invites_count = ?3 WHERE id = ?1",
                params![library, today, count + 1],
            )?;
        }
        Some(account) => {
            if account_ids(conn, account)?.2 == Role::Owner {
                return Err(HubError::Forbidden(
                    "the owner's password is set by the library",
                ));
            }
        }
    }
    let secret = Secret::generate()?;
    let id = AccountId::generate()?;
    let expires_at = now + i64::from(days) * DAY;
    conn.execute(
        "INSERT INTO member_invites
           (public_id, library_id, secret_hash, account_id, payload, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id.as_bytes(),
            library,
            secret.hash(),
            account,
            payload,
            now,
            expires_at
        ],
    )?;
    Ok((secret, id, expires_at))
}

/// Deletes the pending member invite `id` of `library`; returns whether it existed.
pub fn delete_member_invite(
    conn: &Connection,
    library: i64,
    id: &AccountId,
) -> Result<bool, HubError> {
    Ok(conn.execute(
        "DELETE FROM member_invites WHERE public_id = ?1 AND library_id = ?2",
        params![id.as_bytes(), library],
    )? > 0)
}

/// What the member invite `secret` shows, without spending it.
pub fn preview_invite(
    conn: &Connection,
    secret: &Secret,
    now: i64,
) -> Result<InvitePreview, HubError> {
    conn.query_row(
        "SELECT l.handle, a.name, i.payload, i.expires_at
         FROM member_invites i JOIN libraries l ON l.id = i.library_id
         LEFT JOIN accounts a ON a.id = i.account_id
         WHERE i.secret_hash = ?1 AND i.expires_at > ?2",
        params![secret.hash(), now],
        |r| {
            Ok(InvitePreview {
                handle: r.get(0)?,
                name: r.get(1)?,
                payload: r.get(2)?,
                expires_at: r.get(3)?,
            })
        },
    )
    .optional()?
    .ok_or(HubError::InvalidSecret)
}

fn write_password(
    conn: &Connection,
    account: i64,
    password: &Password,
    via: Option<(&str, Option<i64>)>,
    now: i64,
) -> Result<(), HubError> {
    let (via, device) = via.unzip();
    let at = via.map(|_| now);
    conn.execute(
        "UPDATE accounts SET login_hash = ?2, salt = ?3, kdf_memory = ?4, kdf_iterations = ?5,
           bundle = ?6, bundle_rev = bundle_rev + 1, bundle_generations = ?10,
           password_changed_at = coalesce(?7, password_changed_at),
           password_changed_via = coalesce(?8, password_changed_via),
           password_changed_device = CASE WHEN ?7 IS NULL THEN password_changed_device
                                          ELSE ?9 END
         WHERE id = ?1",
        params![
            account,
            password.login_hash,
            password.salt,
            password.kdf.memory_kib,
            password.kdf.iterations,
            password.bundle,
            at,
            via,
            device.flatten(),
            generations_text(&password.generations)
        ],
    )?;
    Ok(())
}

/// Spends the member invite `secret`: creates the reader account `redeem.name` with
/// the password (a new person; `NameTaken` leaves the invite unspent) or sets the new
/// password of the account it resets; then adds the device (see [`add_device`]).
pub fn redeem_invite(
    conn: &mut Connection,
    secret: &Secret,
    redeem: &Redeem<'_>,
    max_devices: u64,
    now: i64,
) -> Result<NewDevice, HubError> {
    let tx = conn.transaction()?;
    let found: Option<(i64, [u8; 16], i64, Option<i64>)> = tx
        .query_row(
            "DELETE FROM member_invites WHERE secret_hash = ?1 AND expires_at > ?2
             RETURNING id, public_id, library_id, account_id",
            params![secret.hash(), now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((_, invite_id, library, existing)) = found else {
        return Err(HubError::InvalidSecret);
    };
    // A suspended library takes no new people; a reset of a password still works.
    if existing.is_none() && library_suspended(&tx, library)? {
        return Err(HubError::Suspended);
    }
    let account = match existing {
        Some(account) => {
            write_password(&tx, account, redeem.password, Some(("reset", None)), now)?;
            account
        }
        None => {
            let name = redeem
                .name
                .ok_or(HubError::BadRequest("a name is required"))?;
            if name_taken(&tx, library, name)? {
                return Err(HubError::NameTaken);
            }
            let id = AccountId::generate()?;
            tx.execute(
                concat!(
                    "INSERT INTO accounts
                       (id, library_id, public_id, name, role, invite_id, created_at,
                        last_seen_at)
                     VALUES (",
                    next_id!("accounts"),
                    ", ?1, ?2, ?3, 'reader', ?4, ?5, ?5)"
                ),
                params![library, id.as_bytes(), name, invite_id, now],
            )?;
            let account = tx.last_insert_rowid();
            write_password(&tx, account, redeem.password, None, now)?;
            account
        }
    };
    let device = add_device(
        &tx,
        account,
        max_devices,
        redeem.device_name,
        redeem.remove_device,
        now,
    )?;
    tx.commit()?;
    Ok(device)
}

/// Whether an account of `library` has `name`, or a deleted one's hold keeps it
/// (exactly: names are not folded, V3 Phase 44 decision 4).
fn name_taken(conn: &Connection, library: i64, name: &str) -> Result<bool, HubError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM accounts WHERE library_id = ?1 AND name = ?2
             UNION ALL
             SELECT 1 FROM held_names WHERE library_id = ?1 AND name = ?2
             LIMIT 1",
            params![library, name],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The hub's secret for fake salts.
pub(crate) fn hub_key(conn: &Connection) -> Result<Vec<u8>, HubError> {
    Ok(conn.query_row("SELECT key FROM hub_secret WHERE id = 1", [], |r| r.get(0))?)
}

/// The salt and parameters of the account `name.handle` (normalized). An unknown
/// address and an account without a password get a fake salt, the same on every
/// call, with the current `defaults`.
pub fn prelogin(
    conn: &Connection,
    name: &str,
    handle: &str,
    defaults: &PasswordsConfig,
) -> Result<Prelogin, HubError> {
    let found: Option<(Vec<u8>, u32, u32)> = conn
        .query_row(
            "SELECT a.salt, a.kdf_memory, a.kdf_iterations
             FROM accounts a JOIN libraries l ON l.id = a.library_id
             WHERE l.handle = ?1 AND a.name = ?2 AND a.login_hash IS NOT NULL",
            params![handle, name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((salt, memory_kib, iterations)) = found {
        return Ok(Prelogin {
            salt,
            kdf: Kdf {
                memory_kib,
                iterations,
            },
        });
    }
    use hmac::{Hmac, Mac as _};
    let mut mac = <Hmac<sha2::Sha256> as hmac::KeyInit>::new_from_slice(&hub_key(conn)?)
        .map_err(|_| HubError::BadRequest("invalid hub secret"))?;
    mac.update(b"shelfgauge fake salt\0");
    mac.update(shelfgauge_core::address::account_key(name, handle).as_bytes());
    let salt = mac.finalize().into_bytes()[..SALT_LEN].to_vec();
    Ok(Prelogin {
        salt,
        kdf: defaults.into(),
    })
}

/// Signs in to `name.handle` (normalized) with the login key and adds the device (see
/// [`add_device`]). A wrong key, an unknown address and an account without a password
/// are all `InvalidLogin`.
#[allow(clippy::too_many_arguments)]
pub fn login(
    conn: &mut Connection,
    name: &str,
    handle: &str,
    login_key: &[u8],
    device_name: Option<&[u8]>,
    remove_device: Option<i64>,
    max_devices: u64,
    now: i64,
) -> Result<NewDevice, HubError> {
    let tx = conn.transaction()?;
    let found: Option<(i64, Vec<u8>)> = tx
        .query_row(
            "SELECT a.id, a.login_hash FROM accounts a JOIN libraries l ON l.id = a.library_id
             WHERE l.handle = ?1 AND a.name = ?2 AND a.login_hash IS NOT NULL",
            params![handle, name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let hash = login_hash(login_key);
    let account = match found {
        Some((account, stored)) if same_hash(&stored, &hash) => account,
        _ => return Err(HubError::InvalidLogin),
    };
    let device = add_device(&tx, account, max_devices, device_name, remove_device, now)?;
    tx.commit()?;
    Ok(device)
}

/// `Ok` if `login_key` is the current password's of `account`, else `InvalidLogin`
/// (also for an account without a password).
pub fn check_password(conn: &Connection, account: i64, login_key: &[u8]) -> Result<(), HubError> {
    let stored: Option<Vec<u8>> = conn.query_row(
        "SELECT login_hash FROM accounts WHERE id = ?1",
        [account],
        |r| r.get(0),
    )?;
    match stored {
        Some(stored) if same_hash(&stored, &login_hash(login_key)) => Ok(()),
        _ => Err(HubError::InvalidLogin),
    }
}

/// A stored key bundle: sealed under the password's wrapping key, with the revision
/// a change must name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    /// The sealed key slots.
    pub sealed: Vec<u8>,
    /// How many times it was written.
    pub rev: i64,
    /// The personal key generations it holds, as its writer said.
    pub generations: Vec<u32>,
    /// The generations of the hub's copy under the recovery code, `None` without one.
    pub recovery_generations: Option<Vec<u32>>,
    /// How many times the recovery copy was written.
    pub recovery_rev: i64,
}

/// The salt, parameters and sealed bundle of `account` (`NotFound` without a
/// password).
pub fn bundle(conn: &Connection, account: i64) -> Result<(Prelogin, Bundle), HubError> {
    conn.prepare_cached(
        "SELECT salt, kdf_memory, kdf_iterations, bundle, bundle_rev, bundle_generations,
                recovery IS NOT NULL, recovery_generations, recovery_rev FROM accounts
         WHERE id = ?1 AND login_hash IS NOT NULL",
    )?
    .query_row([account], |r| {
        Ok((
            Prelogin {
                salt: r.get(0)?,
                kdf: Kdf {
                    memory_kib: r.get(1)?,
                    iterations: r.get(2)?,
                },
            },
            Bundle {
                sealed: r.get(3)?,
                rev: r.get(4)?,
                generations: parse_generations(&r.get::<_, String>(5)?),
                recovery_generations: r
                    .get::<_, bool>(6)?
                    .then(|| r.get::<_, String>(7).map(|t| parse_generations(&t)))
                    .transpose()?,
                recovery_rev: r.get(8)?,
            },
        ))
    })
    .optional()?
    .ok_or(HubError::NotFound)
}

/// Whether the hub holds a copy of `account`'s keys under a recovery code.
pub fn has_recovery(conn: &Connection, account: i64) -> Result<bool, HubError> {
    Ok(conn.query_row(
        "SELECT recovery IS NOT NULL FROM accounts WHERE id = ?1",
        [account],
        |r| r.get(0),
    )?)
}

/// Replaces the password of `account`; `via` and `device` are told to its devices
/// (see [`PasswordChange`]). With `rev`, only if the bundle is still at that revision
/// (`BundleChanged` otherwise: another device wrote it since this one read it).
pub fn set_password(
    conn: &Connection,
    account: i64,
    password: &Password,
    via: &str,
    device: Option<i64>,
    rev: Option<i64>,
    now: i64,
) -> Result<(), HubError> {
    if let Some(rev) = rev {
        let current: i64 = conn.query_row(
            "SELECT bundle_rev FROM accounts WHERE id = ?1",
            [account],
            |r| r.get(0),
        )?;
        if current != rev {
            return Err(HubError::BundleChanged);
        }
    }
    write_password(conn, account, password, Some((via, device)), now)
}

/// The last password change of `account`, if any.
pub fn password_change(
    conn: &Connection,
    account: i64,
) -> Result<Option<PasswordChange>, HubError> {
    let (at, via, device): (Option<i64>, Option<String>, Option<i64>) = conn
        .prepare_cached(
            "SELECT password_changed_at, password_changed_via, password_changed_device
         FROM accounts WHERE id = ?1",
        )?
        .query_row([account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(at
        .zip(via)
        .map(|(at, via)| PasswordChange { at, via, device }))
}

/// Sets the password of `account` from one of its devices without the current one,
/// after a reset (V3 Phase 43, S3): only while the last change is a `reset` and only
/// from a device made before it (not the one that redeemed the link), once (the change
/// is then the device's), and with `rev` as [`set_password`]. `Forbidden` otherwise.
pub fn set_password_after_reset(
    conn: &Connection,
    account: i64,
    device: i64,
    password: &Password,
    rev: i64,
    now: i64,
) -> Result<(), HubError> {
    let change = password_change(conn, account)?;
    let created: i64 = conn.query_row(
        "SELECT created_at FROM devices WHERE id = ?1 AND account_id = ?2",
        params![device, account],
        |r| r.get(0),
    )?;
    match change {
        Some(c) if c.via == "reset" && created < c.at => {}
        _ => {
            return Err(HubError::Forbidden(
                "only a device signed in before a reset sets a password without the current one",
            ));
        }
    }
    set_password(
        conn,
        account,
        password,
        "device",
        Some(device),
        Some(rev),
        now,
    )
}

/// Replaces (or with `None` removes) the hub's copy of `account`'s key slots under its
/// recovery code, if the copy is still at revision `rev` (`BundleChanged` otherwise).
pub fn set_recovery(
    conn: &Connection,
    account: i64,
    recovery: Option<&Recovery>,
    rev: i64,
) -> Result<(), HubError> {
    let changed = conn.execute(
        "UPDATE accounts SET recovery = ?2, recovery_hash = ?3, recovery_generations = ?4,
           recovery_rev = recovery_rev + 1
         WHERE id = ?1 AND recovery_rev = ?5",
        params![
            account,
            recovery.map(|r| r.sealed.as_slice()),
            recovery.map(|r| r.login_hash),
            recovery.map_or_else(String::new, |r| generations_text(&r.generations)),
            rev
        ],
    )?;
    if changed == 0 {
        return Err(HubError::BundleChanged);
    }
    Ok(())
}

/// The account `name.handle` (normalized) whose recovery copy opens with the recovery
/// login `login_key`, with the copy; `InvalidLogin` for an unknown address, an account
/// without a copy and a wrong code alike.
pub fn recovery_copy(
    conn: &Connection,
    name: &str,
    handle: &str,
    login_key: &[u8],
) -> Result<(i64, Vec<u8>), HubError> {
    let found: Option<(i64, Vec<u8>, Vec<u8>)> = conn
        .query_row(
            "SELECT a.id, a.recovery_hash, a.recovery
             FROM accounts a JOIN libraries l ON l.id = a.library_id
             WHERE l.handle = ?1 AND a.name = ?2 AND a.recovery IS NOT NULL",
            params![handle, name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match found {
        Some((account, stored, sealed)) if same_hash(&stored, &login_hash(login_key)) => {
            Ok((account, sealed))
        }
        _ => Err(HubError::InvalidLogin),
    }
}

/// Recovers `name.handle` with its recovery code's login: sets the new `password`
/// (told to the other devices as `recovery`; they stay signed in, S2) and adds the
/// device (see [`add_device`]). `InvalidLogin` as [`recovery_copy`].
#[allow(clippy::too_many_arguments)]
pub fn recover(
    conn: &mut Connection,
    name: &str,
    handle: &str,
    login_key: &[u8],
    password: &Password,
    device_name: Option<&[u8]>,
    remove_device: Option<i64>,
    max_devices: u64,
    now: i64,
) -> Result<NewDevice, HubError> {
    let tx = conn.transaction()?;
    let (account, _) = recovery_copy(&tx, name, handle, login_key)?;
    let device = add_device(&tx, account, max_devices, device_name, remove_device, now)?;
    write_password(
        &tx,
        account,
        password,
        Some(("recovery", Some(device.device))),
        now,
    )?;
    tx.commit()?;
    Ok(device)
}

/// Marks the reader account `account` for deletion at `delete_at` (an earlier pending
/// date stays); it is read only until then. The owner account ends only with its
/// library.
pub fn mark_for_deletion(conn: &Connection, account: i64, delete_at: i64) -> Result<i64, HubError> {
    let (_, _, role) = account_ids(conn, account)?;
    if role == Role::Owner {
        return Err(HubError::Forbidden(
            "the owner account ends only with its library",
        ));
    }
    Ok(conn.query_row(
        "UPDATE accounts SET delete_at = min(coalesce(delete_at, ?2), ?2) WHERE id = ?1
         RETURNING delete_at",
        params![account, delete_at],
        |r| r.get(0),
    )?)
}

/// Cancels a pending deletion of `account`; returns whether one was pending.
pub fn cancel_deletion(conn: &Connection, account: i64) -> Result<bool, HubError> {
    Ok(conn.execute(
        "UPDATE accounts SET delete_at = NULL WHERE id = ?1 AND delete_at IS NOT NULL",
        [account],
    )? > 0)
}

/// When the admin's deletion of `account` takes effect, if one is pending.
pub fn delete_at(conn: &Connection, account: i64) -> Result<Option<i64>, HubError> {
    Ok(conn
        .prepare_cached("SELECT delete_at FROM accounts WHERE id = ?1")?
        .query_row([account], |r| r.get(0))?)
}

/// Deletes, at most `limit`, the accounts whose pending deletion is due, and holds
/// their names; returns their internal ids.
pub fn delete_due_accounts(
    conn: &Connection,
    now: i64,
    limit: usize,
) -> Result<Vec<i64>, HubError> {
    let tx = conn.unchecked_transaction()?;
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM accounts WHERE delete_at <= ?1 AND role = 'reader' LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit as i64], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    end_accounts(&tx, &ids, now)?;
    tx.commit()?;
    Ok(ids)
}

fn insert_device(
    conn: &Connection,
    account: i64,
    name: Option<&[u8]>,
    now: i64,
) -> Result<NewDevice, HubError> {
    let device = insert_device_unmarked(conn, account, name, now)?;
    // A sign-in on a device is the library's first use (V3 Phase 44, decision 3).
    mark_first_use(conn, device.library, now)?;
    Ok(device)
}

/// [`insert_device`] without marking the library's first use.
fn insert_device_unmarked(
    conn: &Connection,
    account: i64,
    name: Option<&[u8]>,
    now: i64,
) -> Result<NewDevice, HubError> {
    let token = Secret::generate()?;
    conn.execute(
        concat!(
            "INSERT INTO devices (id, account_id, token_hash, name, created_at, last_seen_at)
             VALUES (",
            next_id!("devices"),
            ", ?1, ?2, ?3, ?4, ?4)"
        ),
        params![account, token.hash(), name, now],
    )?;
    let device = conn.last_insert_rowid();
    conn.execute(
        "UPDATE accounts SET last_seen_at = ?2 WHERE id = ?1",
        params![account, now],
    )?;
    let (library, account_id, library_id): (i64, [u8; 16], [u8; 16]) = conn.query_row(
        "SELECT a.library_id, a.public_id, l.public_id
         FROM accounts a JOIN libraries l ON l.id = a.library_id WHERE a.id = ?1",
        [account],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok(NewDevice {
        library,
        account,
        account_id: AccountId::new(account_id),
        library_id: AccountId::new(library_id),
        device,
        token,
    })
}

/// Adds a device to `account`, first removing its device `remove` if given (it must
/// exist). At `max_devices` (0 = no limit) the answer is `DeviceLimit` with the
/// account's devices, so the person can choose one to remove; the caller's
/// transaction is then rolled back.
pub fn add_device(
    conn: &Connection,
    account: i64,
    max_devices: u64,
    name: Option<&[u8]>,
    remove: Option<i64>,
    now: i64,
) -> Result<NewDevice, HubError> {
    if let Some(remove) = remove
        && !remove_device(conn, account, remove)?
    {
        return Err(HubError::NotFound);
    }
    if max_devices > 0 {
        let list = devices(conn, account)?;
        if list.len() as u64 >= max_devices {
            return Err(HubError::DeviceLimit(list));
        }
    }
    insert_device(conn, account, name, now)
}

/// Stores a new pairing secret of `account` with its sealed `payload` (the key slots
/// under the link's one-time key), valid for [`PAIRING_TTL`]. Earlier pairings of the
/// account stay valid until they expire or are used.
pub fn create_pairing(
    conn: &Connection,
    account: i64,
    payload: &[u8],
    now: i64,
) -> Result<Secret, HubError> {
    let secret = Secret::generate()?;
    conn.execute("DELETE FROM pairings WHERE expires_at <= ?1", [now])?;
    conn.execute(
        "INSERT INTO pairings (secret_hash, account_id, payload, expires_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![secret.hash(), account, payload, now + PAIRING_TTL],
    )?;
    Ok(secret)
}

/// A pairing refused at the device limit: the account's devices (for the person to
/// choose one to remove) and the sealed payload (so the new device can open their
/// names); the pairing stays unspent.
#[derive(Debug)]
pub struct PairingLimit {
    /// The account's devices.
    pub devices: Vec<DeviceInfo>,
    /// The pairing's sealed payload.
    pub payload: Vec<u8>,
}

/// Uses up a pairing secret and issues a device token of its account with the
/// pairing's sealed payload, first removing the account's device `remove` if given.
/// At `max_devices` the answer is `Ok(Err(..))` and the secret stays unspent.
pub fn pair(
    conn: &mut Connection,
    secret: &Secret,
    max_devices: u64,
    name: Option<&[u8]>,
    remove: Option<i64>,
    now: i64,
) -> Result<Result<(NewDevice, Vec<u8>), PairingLimit>, HubError> {
    let tx = conn.transaction()?;
    let found: Option<(i64, Vec<u8>, i64)> = tx
        .query_row(
            "DELETE FROM pairings WHERE secret_hash = ?1
             RETURNING account_id, payload, expires_at",
            [secret.hash()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (account, payload) = match found {
        Some((account, payload, expires_at)) if expires_at > now => (account, payload),
        Some(_) => {
            // The expired secret is gone either way.
            tx.commit()?;
            return Err(HubError::InvalidSecret);
        }
        None => return Err(HubError::InvalidSecret),
    };
    let device = match add_device(&tx, account, max_devices, name, remove, now) {
        // Rolled back: the secret stays.
        Err(HubError::DeviceLimit(devices)) => {
            return Ok(Err(PairingLimit { devices, payload }));
        }
        other => other?,
    };
    tx.commit()?;
    Ok(Ok((device, payload)))
}

/// The devices of `account`, oldest first.
pub fn devices(conn: &Connection, account: i64) -> Result<Vec<DeviceInfo>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, created_at, last_seen_at FROM devices
         WHERE account_id = ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([account], |r| {
        Ok(DeviceInfo {
            id: r.get(0)?,
            name: r.get(1)?,
            created_at: r.get(2)?,
            last_seen_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Sets the sealed name of the device `device` of `account`; false if there is no
/// such device.
pub fn set_device_name(
    conn: &Connection,
    account: i64,
    device: i64,
    name: Option<&[u8]>,
) -> Result<bool, HubError> {
    let changed = conn.execute(
        "UPDATE devices SET name = ?3 WHERE id = ?1 AND account_id = ?2",
        params![device, account, name],
    )?;
    Ok(changed > 0)
}

/// Removes the device `device` of `account` (its token stops working); false if there
/// is no such device.
pub fn remove_device(conn: &Connection, account: i64, device: i64) -> Result<bool, HubError> {
    let changed = conn.execute(
        "DELETE FROM devices WHERE id = ?1 AND account_id = ?2",
        params![device, account],
    )?;
    Ok(changed > 0)
}

/// What `library` stores in bytes (blobs, catalog blobs, its accounts' records), from
/// its counter (V15): what the byte quota is checked against; 0 for no such library.
pub fn library_bytes(conn: &Connection, library: i64) -> Result<u64, HubError> {
    let bytes: Option<i64> = conn
        .prepare_cached("SELECT used_bytes FROM libraries WHERE id = ?1")?
        .query_row([library], |r| r.get(0))
        .optional()?;
    Ok(bytes.unwrap_or(0).max(0) as u64)
}

/// The publications of `library`, from its counter (V15); 0 for no such library.
pub fn library_publications(conn: &Connection, library: i64) -> Result<u64, HubError> {
    let count: Option<i64> = conn
        .prepare_cached("SELECT publication_count FROM libraries WHERE id = ?1")?
        .query_row([library], |r| r.get(0))
        .optional()?;
    Ok(count.unwrap_or(0).max(0) as u64)
}

/// The accounts of `library`, the owner's included.
pub fn library_accounts(conn: &Connection, library: i64) -> Result<u64, HubError> {
    let count: i64 = conn
        .prepare_cached("SELECT count(*) FROM accounts WHERE library_id = ?1")?
        .query_row([library], |r| r.get(0))?;
    Ok(count as u64)
}

/// What `library` stores: bytes and publications from its counters, accounts,
/// devices and records counted.
pub fn library_usage(conn: &Connection, library: i64) -> Result<Usage, HubError> {
    let (accounts, devices, records): (i64, i64, i64) = conn
        .prepare_cached(
            "SELECT (SELECT count(*) FROM accounts WHERE library_id = ?1),
                    (SELECT count(*) FROM devices d JOIN accounts a ON a.id = d.account_id
                     WHERE a.library_id = ?1),
                    (SELECT count(*) FROM records r JOIN accounts a ON a.id = r.account_id
                     WHERE a.library_id = ?1)",
        )?
        .query_row([library], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(Usage {
        bytes: library_bytes(conn, library)?,
        publications: library_publications(conn, library)?,
        accounts: accounts as u64,
        devices: devices as u64,
        records: records as u64,
    })
}

/// What `library` stores, summed over every row (the counters of [`library_bytes`]
/// and [`library_publications`] give the first two in O(1)): for the operator's
/// commands and the library's own view.
pub fn usage(conn: &Connection, library: i64) -> Result<Usage, HubError> {
    Ok(conn.query_row(
        "SELECT
           coalesce((SELECT sum(b.size) FROM blobs b
                     JOIN publications p ON p.id = b.publication_id
                     WHERE p.library_id = ?1), 0)
         + coalesce((SELECT sum(size) FROM catalog_blobs WHERE library_id = ?1), 0)
         + coalesce((SELECT sum(length(r.data)) FROM records r
                     JOIN accounts a ON a.id = r.account_id
                     WHERE a.library_id = ?1), 0),
           (SELECT count(*) FROM publications WHERE library_id = ?1),
           (SELECT count(*) FROM accounts WHERE library_id = ?1),
           (SELECT count(*) FROM devices d JOIN accounts a ON a.id = d.account_id
            WHERE a.library_id = ?1),
           (SELECT count(*) FROM records r JOIN accounts a ON a.id = r.account_id
            WHERE a.library_id = ?1)",
        [library],
        |r| {
            Ok(Usage {
                bytes: r.get::<_, i64>(0)? as u64,
                publications: r.get::<_, i64>(1)? as u64,
                accounts: r.get::<_, i64>(2)? as u64,
                devices: r.get::<_, i64>(3)? as u64,
                records: r.get::<_, i64>(4)? as u64,
            })
        },
    )?)
}

/// The own quotas of `library` (none if there is no such library).
pub fn library_quotas(conn: &Connection, library: i64) -> Result<Option<LibraryQuotas>, HubError> {
    let quotas = conn
        .prepare_cached("SELECT max_bytes, max_publications FROM libraries WHERE id = ?1")?
        .query_row([library], |r| {
            let value = |i: usize| r.get::<_, Option<i64>>(i).map(|v| v.map(|v| v as u64));
            Ok(LibraryQuotas {
                max_bytes: value(0)?,
                max_publications: value(1)?,
            })
        })
        .optional()?;
    Ok(quotas)
}

/// Sets the own quotas of `library`; returns whether the library exists.
pub fn set_library_quotas(
    conn: &Connection,
    library: i64,
    quotas: &LibraryQuotas,
) -> Result<bool, HubError> {
    let value = |v: Option<u64>| v.map(|v| v as i64);
    let changed = conn.execute(
        "UPDATE libraries SET max_bytes = ?2, max_publications = ?3 WHERE id = ?1",
        params![
            library,
            value(quotas.max_bytes),
            value(quotas.max_publications)
        ],
    )?;
    Ok(changed > 0)
}

/// The byte quota of a library in probation: `probation_max_bytes` (0 = none), never
/// above its quota `max_bytes` (0 = no limit).
pub fn probation_bytes(max_bytes: u64, probation_max_bytes: u64) -> u64 {
    match (max_bytes, probation_max_bytes) {
        (max, 0) => max,
        (0, probation) => probation,
        (max, probation) => max.min(probation),
    }
}

/// The quotas in effect for `library` at `now`: its own over the hub's, and during
/// probation at most `probation_max_bytes` (never above a smaller quota).
pub fn effective_quotas(
    conn: &Connection,
    library: i64,
    rules: &QuotaRules,
    now: i64,
) -> Result<QuotasConfig, HubError> {
    let mut quotas = library_quotas(conn, library)?
        .unwrap_or_default()
        .over(&rules.quotas);
    if rules.probation_days > 0 && rules.probation_max_bytes > 0 {
        let sql = format!(
            "SELECT {} FROM libraries l WHERE l.id = ?1",
            probation_end_sql("?2")
        );
        let end: Option<i64> = conn
            .prepare_cached(&sql)?
            .query_row(params![library, rules.probation_days], |r| r.get(0))
            .optional()?;
        if end.is_some_and(|end| now < end) {
            quotas.max_bytes = probation_bytes(quotas.max_bytes, rules.probation_max_bytes);
        }
    }
    Ok(quotas)
}

/// The bytes the hub stores for all libraries: blobs and records (kept in
/// `hub_bytes` by triggers).
pub fn total_bytes(conn: &Connection) -> Result<u64, HubError> {
    let bytes: i64 = conn
        .prepare_cached("SELECT bytes FROM hub_bytes WHERE id = 1")?
        .query_row([], |r| r.get(0))?;
    Ok(bytes as u64)
}

/// `Err(Full)` when the hub stores more than `max_total_bytes` (0 = no limit).
fn check_total(conn: &Connection, max_total_bytes: u64) -> Result<(), HubError> {
    if max_total_bytes > 0 && total_bytes(conn)? > max_total_bytes {
        return Err(HubError::Full);
    }
    Ok(())
}

/// The publications of `library`, oldest first.
pub fn publications(conn: &Connection, library: i64) -> Result<Vec<PublicationInfo>, HubError> {
    let mut stmt = conn.prepare_cached(
        "SELECT p.public_id, p.created_at, p.last_opened_at,
                coalesce(sum(b.size), 0), count(b.path), p.scope, p.expires_at
         FROM publications p LEFT JOIN blobs b ON b.publication_id = p.id
         WHERE p.library_id = ?1 GROUP BY p.id ORDER BY p.id",
    )?;
    let rows = stmt.query_map([library], |r| {
        Ok(PublicationInfo {
            id: PublicationId::new(r.get(0)?),
            created_at: r.get(1)?,
            last_opened_at: r.get(2)?,
            bytes: r.get::<_, i64>(3)? as u64,
            blobs: r.get::<_, i64>(4)? as u64,
            shared: r.get::<_, String>(5)? == AUDIENCE,
            expires_at: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The publication `id` of `library`: its row id, or `NotFound` (also for another
/// library's publication) or `Gone` (taken down).
///
/// Every check whether an account may read a publication goes through here: one of
/// its library's.
fn own_publication(conn: &Connection, library: i64, id: &PublicationId) -> Result<i64, HubError> {
    let found: Option<(i64, i64)> = conn
        .prepare_cached("SELECT id, library_id FROM publications WHERE public_id = ?1")?
        .query_row([id.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    match found {
        Some((row, owner)) if owner == library => Ok(row),
        Some(_) => Err(HubError::NotFound),
        None if is_taken_down(conn, id)? => Err(HubError::Gone),
        None => Err(HubError::NotFound),
    }
}

/// The scope of a shared copy in `publications.scope`.
const AUDIENCE: &str = "audience";

/// Whether the publication row `row` is a shared copy, and when it goes.
fn publication_scope(conn: &Connection, row: i64) -> Result<(bool, Option<i64>), HubError> {
    Ok(conn
        .prepare_cached("SELECT scope, expires_at FROM publications WHERE id = ?1")?
        .query_row([row], |r| {
            Ok((r.get::<_, String>(0)? == AUDIENCE, r.get(1)?))
        })?)
}

fn is_taken_down(conn: &Connection, id: &PublicationId) -> Result<bool, HubError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM takedowns WHERE public_id = ?1",
            [id.as_bytes()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// What [`reserve_blob`] replaced, for [`release_blob`] when writing the file fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reservation {
    publication: i64,
    old_size: Option<i64>,
    created: bool,
}

/// Records the blob `path` of publication `id` with `size` bytes for `library`
/// before its file is written: creates the publication on its first blob (taken-down
/// ids are refused, another library's id is "not found"), checks the library's
/// publication and byte quotas (its own over the hub's `defaults`) and the hub's
/// `max_total_bytes`. A copy for the library's members; [`reserve_scoped_blob`] for
/// a shared one.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn reserve_blob(
    conn: &mut Connection,
    library: i64,
    id: &PublicationId,
    path: BlobPath,
    size: u64,
    rules: &QuotaRules,
    max_total_bytes: u64,
    now: i64,
) -> Result<Reservation, HubError> {
    reserve_scoped_blob(
        conn,
        library,
        id,
        path,
        size,
        rules,
        max_total_bytes,
        now,
        None,
    )
}

/// [`reserve_blob`] for a copy for the members (`shared` `None`) or a copy shared with
/// other libraries' people that goes at `shared` (V3 Phase 52; the time is set by the
/// first blob). A blob of the other kind than the publication's is refused, and so is
/// one of a shared copy past its time.
#[allow(clippy::too_many_arguments)]
pub fn reserve_scoped_blob(
    conn: &mut Connection,
    library: i64,
    id: &PublicationId,
    path: BlobPath,
    size: u64,
    rules: &QuotaRules,
    max_total_bytes: u64,
    now: i64,
    shared: Option<i64>,
) -> Result<Reservation, HubError> {
    let tx = conn.transaction()?;
    let quotas = effective_quotas(&tx, library, rules, now)?;
    let (publication, created) = match own_publication(&tx, library, id) {
        Ok(row) => {
            let (is_shared, expires_at) = publication_scope(&tx, row)?;
            if is_shared != shared.is_some() {
                return Err(HubError::BadRequest(
                    "the publication is of the other scope",
                ));
            }
            if expires_at.is_some_and(|at| at <= now) {
                return Err(HubError::NotFound);
            }
            (row, false)
        }
        Err(HubError::NotFound) => {
            let taken: Option<i64> = tx
                .prepare_cached("SELECT library_id FROM publications WHERE public_id = ?1")?
                .query_row([id.as_bytes()], |r| r.get(0))
                .optional()?;
            if taken.is_some() {
                return Err(HubError::NotFound);
            }
            if quotas.max_publications > 0
                && library_publications(&tx, library)? >= quotas.max_publications
            {
                return Err(HubError::Quota("publications"));
            }
            tx.prepare_cached(
                "INSERT INTO publications
                   (public_id, library_id, created_at, last_opened_at, scope, expires_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5)",
            )?
            .execute(params![
                id.as_bytes(),
                library,
                now,
                if shared.is_some() {
                    AUDIENCE
                } else {
                    "library"
                },
                shared,
            ])?;
            let publication = tx.last_insert_rowid();
            mark_first_use(&tx, library, now)?;
            (publication, true)
        }
        Err(e) => return Err(e),
    };
    let path = path.to_string();
    let old_size: Option<i64> = tx
        .prepare_cached("SELECT size FROM blobs WHERE publication_id = ?1 AND path = ?2")?
        .query_row(params![publication, path], |r| r.get(0))
        .optional()?;
    tx.prepare_cached(
        "INSERT INTO blobs (publication_id, path, size) VALUES (?1, ?2, ?3)
         ON CONFLICT (publication_id, path) DO UPDATE SET size = excluded.size",
    )?
    .execute(params![publication, path, size as i64])?;
    if quotas.max_bytes > 0 && library_bytes(&tx, library)? > quotas.max_bytes {
        return Err(HubError::Quota("bytes"));
    }
    if old_size.is_none_or(|old| size as i64 > old) {
        // A blob that does not grow is let through on a full hub.
        check_total(&tx, max_total_bytes)?;
    }
    tx.commit()?;
    Ok(Reservation {
        publication,
        old_size,
        created,
    })
}

impl Reservation {
    /// Whether the blob existed before (it is replaced).
    pub fn replaced(&self) -> bool {
        self.old_size.is_some()
    }

    /// Whether this blob created the publication (its first).
    pub fn created(&self) -> bool {
        self.created
    }
}

/// Undoes a [`reserve_blob`] whose file could not be written.
pub fn release_blob(
    conn: &Connection,
    reservation: Reservation,
    path: BlobPath,
) -> Result<(), HubError> {
    let path = path.to_string();
    match reservation.old_size {
        Some(size) => conn
            .prepare_cached("UPDATE blobs SET size = ?3 WHERE publication_id = ?1 AND path = ?2")?
            .execute(params![reservation.publication, path, size])?,
        None => conn
            .prepare_cached("DELETE FROM blobs WHERE publication_id = ?1 AND path = ?2")?
            .execute(params![reservation.publication, path])?,
    };
    if reservation.created {
        conn.prepare_cached(
            "DELETE FROM publications WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM blobs WHERE publication_id = ?1)",
        )?
        .execute([reservation.publication])?;
    }
    Ok(())
}

/// Checks that `library` (its token or a device of one of its accounts) may read the
/// blob `path` of publication `id` and that it exists; a fetch of the manifest counts
/// as opening the publication (at most hourly, a mark for [`write_seen`]). A copy shared with other libraries' people is "not
/// found" to a device (`device`): members read their library's own copies.
pub fn open_blob(
    conn: &Connection,
    library: i64,
    id: &PublicationId,
    path: BlobPath,
    now: i64,
    device: bool,
) -> Result<SeenBatch, HubError> {
    let publication = own_publication(conn, library, id)?;
    if device && publication_scope(conn, publication)?.0 {
        return Err(HubError::NotFound);
    }
    let exists = conn
        .prepare_cached("SELECT 1 FROM blobs WHERE publication_id = ?1 AND path = ?2")?
        .query_row(params![publication, path.to_string()], |_| Ok(()))
        .optional()?
        .is_some();
    if !exists {
        return Err(HubError::NotFound);
    }
    let mut seen = SeenBatch::default();
    if path == BlobPath::Manifest {
        let last: i64 = conn
            .prepare_cached("SELECT last_opened_at FROM publications WHERE id = ?1")?
            .query_row([publication], |r| r.get(0))?;
        if now - last >= SEEN_INTERVAL {
            seen.publications.insert(publication, now);
        }
    }
    Ok(seen)
}

/// Checks that a read token of `library` may read the blob `path` of publication
/// `id` (V3 Phase 52): a copy `library` shares, not past its time, and the blob
/// exists. A members' copy, another library's or one gone is "not found" (a taken-down
/// one `Gone`).
pub fn open_shared_blob(
    conn: &Connection,
    library: i64,
    id: &PublicationId,
    path: BlobPath,
    now: i64,
) -> Result<(), HubError> {
    let publication = own_publication(conn, library, id)?;
    let (shared, expires_at) = publication_scope(conn, publication)?;
    if !shared || expires_at.is_none_or(|at| at <= now) {
        return Err(HubError::NotFound);
    }
    conn.prepare_cached("SELECT 1 FROM blobs WHERE publication_id = ?1 AND path = ?2")?
        .query_row(params![publication, path.to_string()], |_| Ok(()))
        .optional()?
        .ok_or(HubError::NotFound)
}

/// Deletes the publication `id` of `library` with its blob rows (the caller removes
/// the files).
pub fn delete_publication(
    conn: &Connection,
    library: i64,
    id: &PublicationId,
) -> Result<(), HubError> {
    let publication = own_publication(conn, library, id)?;
    conn.execute("DELETE FROM publications WHERE id = ?1", [publication])?;
    Ok(())
}

/// Takes the publication `id` down: deletes it (of whichever library) and refuses its
/// id from now on. Returns the internal id of its library, `None` if it did not exist
/// (the id is refused anyway).
pub fn takedown(conn: &Connection, id: &PublicationId, now: i64) -> Result<Option<i64>, HubError> {
    let library: Option<i64> = conn
        .query_row(
            "DELETE FROM publications WHERE public_id = ?1 RETURNING library_id",
            [id.as_bytes()],
            |r| r.get(0),
        )
        .optional()?;
    conn.execute(
        "INSERT OR IGNORE INTO takedowns (public_id, taken_at) VALUES (?1, ?2)",
        params![id.as_bytes(), now],
    )?;
    Ok(library)
}

/// Deletes the members' publications not opened for `days` days (none if `days` is
/// 0) and the shared copies past their time (however often read, V3 Phase 52), at most
/// `limit` of them, and returns their ids (the caller removes the files).
pub fn expire(
    conn: &Connection,
    days: u32,
    now: i64,
    limit: usize,
) -> Result<Vec<PublicationId>, HubError> {
    // With `days` 0 no members' copy is old enough.
    let cutoff = if days == 0 {
        i64::MIN
    } else {
        now - i64::from(days) * DAY
    };
    let mut stmt = conn.prepare(
        "DELETE FROM publications
         WHERE id IN (SELECT id FROM publications
                      WHERE (expires_at IS NULL AND last_opened_at <= ?1)
                         OR expires_at <= ?3
                      LIMIT ?2)
         RETURNING public_id",
    )?;
    let ids = stmt.query_map(params![cutoff, limit as i64, now], |r| {
        Ok(PublicationId::new(r.get(0)?))
    })?;
    Ok(ids.collect::<Result<_, _>>()?)
}

/// What one batch of library and account expiry deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Expired {
    /// Internal ids of the libraries deleted with everything they store.
    pub libraries: Vec<i64>,
    /// Internal ids of the member accounts deleted.
    pub accounts: Vec<i64>,
    /// The ids of the deleted libraries' publications (the caller removes the files).
    pub publications: Vec<PublicationId>,
}

impl Expired {
    /// How many libraries and accounts were deleted.
    pub fn len(&self) -> usize {
        self.libraries.len() + self.accounts.len()
    }

    /// Whether nothing was deleted.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Deletes, at most `limit` together, the libraries neither whose token nor any of
/// whose accounts' devices made a request for `days` days (not while a restore from
/// the library's recovery code waits: its folder is gone, so it is not seen), then the
/// reader accounts
/// none of whose devices did (the library's token keeps no member account alive; the
/// owner account lives with its library); none if `days` is 0.
pub fn expire_libraries(
    conn: &mut Connection,
    days: u32,
    now: i64,
    limit: usize,
) -> Result<Expired, HubError> {
    if days == 0 {
        return Ok(Expired::default());
    }
    let cutoff = now - i64::from(days) * DAY;
    let tx = conn.transaction()?;
    let libraries: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT l.id FROM libraries l
             WHERE max(l.last_seen_at,
                       coalesce((SELECT max(last_seen_at) FROM accounts
                                 WHERE library_id = l.id), 0)) <= ?1
               AND l.id NOT IN (SELECT library_id FROM library_recoveries)
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![cutoff, limit as i64], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut expired = Expired::default();
    for library in libraries {
        expired
            .publications
            .extend(delete_library_rows(&tx, library, now)?.unwrap_or_default());
        expired.libraries.push(library);
    }
    let left = limit.saturating_sub(expired.libraries.len());
    expired.accounts = {
        let mut stmt = tx.prepare(
            "SELECT id FROM accounts WHERE role = 'reader' AND last_seen_at <= ?1 LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![cutoff, left as i64], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    end_accounts(&tx, &expired.accounts, now)?;
    tx.commit()?;
    Ok(expired)
}

/// Deletes, at most `limit`, the libraries nobody used (no sign-in on a device, no
/// publication; not established) created `days` days ago or earlier; none if `days`
/// is 0. Their handles are free at once.
pub fn expire_unused(
    conn: &mut Connection,
    days: u32,
    now: i64,
    limit: usize,
) -> Result<Expired, HubError> {
    if days == 0 {
        return Ok(Expired::default());
    }
    let cutoff = now - i64::from(days) * DAY;
    let tx = conn.transaction()?;
    let libraries: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM libraries
             WHERE first_used_at IS NULL AND established_at IS NULL AND created_at <= ?1
               AND id NOT IN (SELECT library_id FROM library_recoveries)
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![cutoff, limit as i64], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut expired = Expired::default();
    for library in libraries {
        expired
            .publications
            .extend(delete_library_rows(&tx, library, now)?.unwrap_or_default());
        expired.libraries.push(library);
    }
    tx.commit()?;
    Ok(expired)
}

/// The daily sweep of the libraries' standing at `now` (V3 Phase 44): the
/// registration networks of libraries out of probation are erased, the libraries
/// that meet decision 12 are established, the handles of established libraries retired
/// `handle_reuse_days` ago, and those of other used ones and the names of deleted
/// accounts held `name_reuse_days`, are freed (0: never), spent challenges and the day's
/// registrations past their time are dropped. Returns the libraries established.
pub fn sweep_standing(
    conn: &Connection,
    config: &LibrariesConfig,
    now: i64,
) -> Result<Vec<i64>, HubError> {
    let end = probation_end_sql("?2");
    conn.execute(
        &format!(
            "UPDATE libraries AS l SET reg_network = NULL
             WHERE reg_network IS NOT NULL AND {end} <= ?1"
        ),
        params![now, config.probation_days],
    )?;
    let established: Vec<i64> = {
        let mut stmt = conn.prepare(&format!(
            "UPDATE libraries AS l SET established_at = ?1
             WHERE established_at IS NULL AND first_used_at IS NOT NULL
               AND state = 'active' AND {end} <= ?1 AND active_days >= ?3
             RETURNING id"
        ))?;
        let rows = stmt.query_map(
            params![now, config.probation_days, config.established_active_days],
            |r| r.get(0),
        )?;
        rows.collect::<Result<_, _>>()?
    };
    if config.handle_reuse_days > 0 {
        conn.execute(
            "DELETE FROM retired_handles WHERE established = 1 AND retired_at <= ?1",
            [now - i64::from(config.handle_reuse_days) * DAY],
        )?;
    }
    if config.name_reuse_days > 0 {
        let until = now - i64::from(config.name_reuse_days) * DAY;
        conn.execute(
            "DELETE FROM retired_handles WHERE established = 0 AND retired_at <= ?1",
            [until],
        )?;
        conn.execute("DELETE FROM held_names WHERE held_at <= ?1", [until])?;
    }
    conn.execute("DELETE FROM spent_challenges WHERE expires_at <= ?1", [now])?;
    conn.execute("DELETE FROM registrations WHERE at <= ?1", [now - DAY])?;
    Ok(established)
}

/// Sets (`true`) or clears the established status of `library` by the operator; a
/// cleared one counts its days online from 0 again. Returns `None` without such a
/// library, else whether it changed.
pub fn set_established(
    conn: &Connection,
    library: i64,
    established: bool,
    now: i64,
) -> Result<Option<bool>, HubError> {
    let current: Option<Option<i64>> = conn
        .query_row(
            "SELECT established_at FROM libraries WHERE id = ?1",
            [library],
            |r| r.get(0),
        )
        .optional()?;
    let Some(current) = current else {
        return Ok(None);
    };
    if current.is_some() == established {
        return Ok(Some(false));
    }
    if established {
        conn.execute(
            "UPDATE libraries SET established_at = ?2 WHERE id = ?1",
            params![library, now],
        )?;
    } else {
        conn.execute(
            "UPDATE libraries SET established_at = NULL, active_days = 0,
                                  last_active_day = NULL
             WHERE id = ?1",
            [library],
        )?;
    }
    Ok(Some(true))
}

/// Ends the probation of `library` at `now` (`extend_days` `None`), or extends it by
/// that many days from its end (or from `now`, if it ended); returns the new end, or
/// `None` without such a library.
pub fn set_probation(
    conn: &Connection,
    library: i64,
    config: &LibrariesConfig,
    extend_days: Option<u32>,
    now: i64,
) -> Result<Option<i64>, HubError> {
    let Some(standing) = standing(conn, library, config)? else {
        return Ok(None);
    };
    let end = match extend_days {
        None => now.min(standing.probation_end),
        Some(days) => standing.probation_end.max(now) + i64::from(days) * DAY,
    };
    conn.execute(
        "UPDATE libraries SET probation_until = ?2 WHERE id = ?1",
        params![library, end],
    )?;
    Ok(Some(end))
}

/// Deletes `library` with its accounts, devices, invites, publications and records;
/// returns the ids of its publications (the caller removes the files), or `None` if
/// there is no such library.
pub fn delete_library(
    conn: &mut Connection,
    library: i64,
    now: i64,
) -> Result<Option<Vec<PublicationId>>, HubError> {
    let tx = conn.transaction()?;
    let ids = delete_library_rows(&tx, library, now)?;
    tx.commit()?;
    Ok(ids)
}

fn delete_library_rows(
    tx: &Transaction<'_>,
    library: i64,
    now: i64,
) -> Result<Option<Vec<PublicationId>>, HubError> {
    let ids: Vec<PublicationId> = {
        let mut stmt = tx.prepare("SELECT public_id FROM publications WHERE library_id = ?1")?;
        let rows = stmt.query_map([library], |r| Ok(PublicationId::new(r.get(0)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    // The handle of a library that was used is retired (V3 Phase 54): kept without any
    // id, so nobody takes it, nor one that looks like it, for `handle_reuse_days` if
    // the library was established, else for `name_reuse_days`.
    tx.execute(
        "INSERT OR IGNORE INTO retired_handles (handle, skeleton, retired_at, established)
         SELECT handle, coalesce(handle_skeleton, handle), ?2, established_at IS NOT NULL
         FROM libraries
         WHERE id = ?1 AND (established_at IS NOT NULL OR first_used_at IS NOT NULL)",
        params![library, now],
    )?;
    // The foreign keys cascade to accounts, devices, pairings, invites, publications,
    // blobs, records and catalog blobs.
    let deleted = tx.execute("DELETE FROM libraries WHERE id = ?1", [library])?;
    Ok((deleted > 0).then_some(ids))
}

/// The record kinds a member's device writes to ask its library for something: a
/// book of the Showcase (`book_request`) or thumbnails (`cover_request`). Their changes
/// are what [`pending_requests`] reports.
pub const REQUEST_KINDS: [&str; 2] = ["book_request", "cover_request"];

/// A catalog blob of a library as [`catalog_blobs`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogBlobInfo {
    /// Its path (`index`, `c/<n>`, `t/<cover id>`).
    pub path: String,
    /// Its size in bytes.
    pub size: u64,
    /// When it was last written (Unix seconds).
    pub updated_at: i64,
}

/// Stores the catalog blob `path` of `library` (replacing it), within the library's
/// byte quota (its own over the hub's `defaults`) and, when it grows, the hub's
/// `max_total_bytes`. Returns whether it replaced one.
#[allow(clippy::too_many_arguments)]
pub fn put_catalog_blob(
    conn: &mut Connection,
    library: i64,
    path: &str,
    data: &[u8],
    rules: &QuotaRules,
    max_total_bytes: u64,
    now: i64,
) -> Result<bool, HubError> {
    let tx = conn.transaction()?;
    let quotas = effective_quotas(&tx, library, rules, now)?;
    let old_size: Option<i64> = tx
        .prepare_cached("SELECT size FROM catalog_blobs WHERE library_id = ?1 AND path = ?2")?
        .query_row(params![library, path], |r| r.get(0))
        .optional()?;
    tx.prepare_cached(
        "INSERT INTO catalog_blobs (library_id, path, size, data, updated_at, tag)
         VALUES (?1, ?2, ?3, ?4, ?5, randomblob(16))
         ON CONFLICT (library_id, path) DO UPDATE SET
           size = excluded.size, data = excluded.data, updated_at = excluded.updated_at,
           tag = excluded.tag",
    )?
    .execute(params![library, path, data.len() as i64, data, now])?;
    if quotas.max_bytes > 0 && library_bytes(&tx, library)? > quotas.max_bytes {
        return Err(HubError::Quota("bytes"));
    }
    if old_size.is_none_or(|old| data.len() as i64 > old) {
        // A blob that does not grow is let through on a full hub.
        check_total(&tx, max_total_bytes)?;
    }
    tx.commit()?;
    Ok(old_size.is_some())
}

/// A catalog blob read with the `ETag` its reader has.
#[derive(Debug, PartialEq, Eq)]
pub enum CatalogRead {
    /// The blob is still the one named: its `ETag` (the data not read).
    NotModified(String),
    /// The blob and its `ETag`.
    Blob(Vec<u8>, String),
}

/// The `ETag` of a catalog blob's tag: its hex, quoted.
fn catalog_etag(tag: &[u8]) -> String {
    let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
    format!("\"{hex}\"")
}

/// Whether an `If-None-Match` value names `etag` (a list, weak or not, or `*`).
pub fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    (if_none_match.split(','))
        .map(|v| v.trim().trim_start_matches("W/"))
        .any(|v| v == "*" || v == etag)
}

/// The catalog blob `path` of `library` unless `if_none_match` names its `ETag`
/// (then only its tag is read); `NotFound` if there is none.
pub fn catalog_blob_if(
    conn: &Connection,
    library: i64,
    path: &str,
    if_none_match: Option<&str>,
) -> Result<CatalogRead, HubError> {
    let tag: Vec<u8> = conn
        .prepare_cached("SELECT tag FROM catalog_blobs WHERE library_id = ?1 AND path = ?2")?
        .query_row(params![library, path], |r| r.get(0))
        .optional()?
        .ok_or(HubError::NotFound)?;
    let etag = catalog_etag(&tag);
    if if_none_match.is_some_and(|v| etag_matches(v, &etag)) {
        return Ok(CatalogRead::NotModified(etag));
    }
    Ok(CatalogRead::Blob(catalog_blob(conn, library, path)?, etag))
}

/// The catalog blob `path` of `library`, or `NotFound`.
pub fn catalog_blob(conn: &Connection, library: i64, path: &str) -> Result<Vec<u8>, HubError> {
    conn.prepare_cached("SELECT data FROM catalog_blobs WHERE library_id = ?1 AND path = ?2")?
        .query_row(params![library, path], |r| r.get(0))
        .optional()?
        .ok_or(HubError::NotFound)
}

/// Deletes the catalog blob `path` of `library`; `NotFound` if there is none.
pub fn delete_catalog_blob(conn: &Connection, library: i64, path: &str) -> Result<(), HubError> {
    let deleted = conn.execute(
        "DELETE FROM catalog_blobs WHERE library_id = ?1 AND path = ?2",
        params![library, path],
    )?;
    if deleted == 0 {
        return Err(HubError::NotFound);
    }
    Ok(())
}

/// The catalog blobs of `library`, by path.
pub fn catalog_blobs(conn: &Connection, library: i64) -> Result<Vec<CatalogBlobInfo>, HubError> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, size, updated_at FROM catalog_blobs WHERE library_id = ?1 ORDER BY path",
    )?;
    let rows = stmt.query_map([library], |r| {
        Ok(CatalogBlobInfo {
            path: r.get(0)?,
            size: r.get::<_, i64>(1)? as u64,
            updated_at: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Per account of `library` that holds request records ([`REQUEST_KINDS`], tombstones
/// included), the highest sequence number among them: the library keeps the last one
/// it handled per account and syncs an account whose number grew. Its own answer (a
/// request rewritten as refused, or deleted) moves the number once more, after which
/// it settles.
pub fn pending_requests(
    conn: &Connection,
    library: i64,
) -> Result<Vec<(AccountId, i64)>, HubError> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.public_id, max(r.seq) FROM records r
           JOIN accounts a ON a.id = r.account_id
          WHERE a.library_id = ?1 AND r.kind IN (?2, ?3)
          GROUP BY a.id ORDER BY a.id",
    )?;
    let rows = stmt.query_map(params![library, REQUEST_KINDS[0], REQUEST_KINDS[1]], |r| {
        Ok((AccountId::new(r.get(0)?), r.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Applies `changes` of `account` (of `library`) in order, each with the next sequence
/// number; the whole batch is refused if it would exceed the library's byte quota
/// (its own over the hub's `defaults`) or, when it adds bytes, the hub's
/// `max_total_bytes`. Returns the sequence numbers.
///
/// A change with a [`RecordChange::base`] older than the record here is refused alone
/// (`None` in its place; the rest of the batch is applied): a device back from offline
/// never replaces a newer version it has not seen. A change with a base that carries
/// the very bytes kept here is the same push again (its answer was lost): nothing is
/// written, the kept sequence number is the answer.
#[allow(clippy::too_many_arguments)]
pub fn push_records(
    conn: &mut Connection,
    library: i64,
    account: i64,
    changes: &[RecordChange],
    rules: &QuotaRules,
    max_total_bytes: u64,
    now: i64,
) -> Result<Vec<Option<i64>>, HubError> {
    let tx = conn.transaction()?;
    let seqs = push_records_in(&tx, library, account, changes, rules, max_total_bytes, now)?;
    tx.commit()?;
    Ok(seqs)
}

/// [`push_records`] within the transaction `tx` (the caller commits).
#[allow(clippy::too_many_arguments)]
pub fn push_records_in(
    tx: &Transaction<'_>,
    library: i64,
    account: i64,
    changes: &[RecordChange],
    rules: &QuotaRules,
    max_total_bytes: u64,
    now: i64,
) -> Result<Vec<Option<i64>>, HubError> {
    let quotas = effective_quotas(tx, library, rules, now)?;
    let before = if max_total_bytes > 0 {
        total_bytes(tx)?
    } else {
        0
    };
    let mut seqs = Vec::with_capacity(changes.len());
    let mut written = false;
    for change in changes {
        if let Some(base) = change.base {
            let kept: Option<(i64, bool)> = tx
                .prepare_cached(
                    "SELECT seq, data IS ?4 FROM records
                      WHERE account_id = ?1 AND kind = ?2 AND record_id = ?3",
                )?
                .query_row(params![account, change.kind, change.id, change.data], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            match kept {
                Some((seq, true)) => {
                    seqs.push(Some(seq));
                    continue;
                }
                Some((seq, false)) if seq > base => {
                    seqs.push(None);
                    continue;
                }
                _ => {}
            }
        }
        written = true;
        let seq: i64 = tx
            .prepare_cached("UPDATE accounts SET seq = seq + 1 WHERE id = ?1 RETURNING seq")?
            .query_row([account], |r| r.get(0))?;
        tx.prepare_cached(
            "INSERT INTO records (account_id, kind, record_id, seq, data, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (account_id, kind, record_id) DO UPDATE SET
               seq = excluded.seq, data = excluded.data, updated_at = excluded.updated_at",
        )?
        .execute(params![
            account,
            change.kind,
            change.id,
            seq,
            change.data,
            now
        ])?;
        seqs.push(Some(seq));
    }
    if !written {
        return Ok(seqs);
    }
    if quotas.max_bytes > 0 && library_bytes(tx, library)? > quotas.max_bytes {
        return Err(HubError::Quota("bytes"));
    }
    if max_total_bytes > 0 {
        // Deletions and changes that do not grow are let through on a full hub.
        let after = total_bytes(tx)?;
        if after > before && after > max_total_bytes {
            return Err(HubError::Full);
        }
    }
    Ok(seqs)
}

/// Restores personal records (kind `kind`) of `account` from a library's backup:
/// only while the account holds none but those of earlier batches of a restore
/// (`NotEmpty` otherwise: a device wrote or deleted one since), so a restore never
/// overwrites the person's own writes.
#[allow(clippy::too_many_arguments)]
pub fn restore_records(
    conn: &mut Connection,
    library: i64,
    account: i64,
    kind: &str,
    changes: &[RecordChange],
    rules: &QuotaRules,
    max_total_bytes: u64,
    now: i64,
) -> Result<(), HubError> {
    let after: i64 = conn.query_row(
        "SELECT coalesce(restore_seq, 0) FROM accounts WHERE id = ?1",
        [account],
        |r| r.get(0),
    )?;
    let newer = conn
        .query_row(
            "SELECT 1 FROM records WHERE account_id = ?1 AND kind = ?2 AND seq > ?3 LIMIT 1",
            params![account, kind, after],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if newer {
        return Err(HubError::NotEmpty);
    }
    push_records(conn, library, account, changes, rules, max_total_bytes, now)?;
    conn.execute(
        "UPDATE accounts SET restore_seq = seq WHERE id = ?1",
        [account],
    )?;
    Ok(())
}

/// The query of [`pull_records`].
const PULL_RECORDS: &str = "SELECT kind, record_id, seq, data, updated_at FROM records
     WHERE account_id = ?1 AND seq > ?2 AND (?3 OR kind <> 'mail')
     ORDER BY seq";

/// The records of `account` changed after `since`, in sequence order, at most
/// `limit`; and whether more follow. Letters (kind `mail`) only `with_mail`: the
/// account's devices get them, the library's token never (V3 Phase 53).
pub fn pull_records(
    conn: &Connection,
    account: i64,
    since: i64,
    limit: u32,
    with_mail: bool,
) -> Result<(Vec<Record>, bool), HubError> {
    // No `LIMIT ?`: SQLite (3.53) prepares a statement again at every run that binds
    // its LIMIT, parsing the SQL; the rows come in the index's order, so taking
    // `limit + 1` of them reads no more (the load test of 2026-12-11).
    let mut stmt = conn.prepare_cached(PULL_RECORDS)?;
    let rows = stmt.query_map(params![account, since, with_mail], |r| {
        Ok(Record {
            kind: r.get(0)?,
            id: r.get(1)?,
            seq: r.get(2)?,
            data: r.get(3)?,
            updated_at: r.get(4)?,
        })
    })?;
    let mut records: Vec<Record> = rows.take(limit as usize + 1).collect::<Result<_, _>>()?;
    let more = records.len() > limit as usize;
    records.truncate(limit as usize);
    Ok((records, more))
}

/// The last sequence number given out for `account`.
pub fn current_seq(conn: &Connection, account: i64) -> Result<i64, HubError> {
    Ok(conn
        .prepare_cached("SELECT seq FROM accounts WHERE id = ?1")?
        .query_row([account], |r| r.get(0))?)
}

/// Every library with its usage, oldest first (its standing under `config`).
pub fn libraries(
    conn: &Connection,
    config: &LibrariesConfig,
) -> Result<Vec<LibrarySummary>, HubError> {
    summaries(conn, config, None)
}

/// The library `library` as [`libraries`] lists it (`None`: no such library).
pub fn library_summary(
    conn: &Connection,
    config: &LibrariesConfig,
    library: i64,
) -> Result<Option<LibrarySummary>, HubError> {
    Ok(summaries(conn, config, Some(library))?.pop())
}

fn summaries(
    conn: &Connection,
    config: &LibrariesConfig,
    only: Option<i64>,
) -> Result<Vec<LibrarySummary>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT l.id, l.created_at,
                max(l.last_seen_at, coalesce((SELECT max(last_seen_at) FROM accounts
                                              WHERE library_id = l.id), 0)),
                l.state
         FROM libraries l WHERE ?1 IS NULL OR l.id = ?1 ORDER BY l.id",
    )?;
    let rows = stmt.query_map([only], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    let rows: Vec<(i64, i64, i64, String)> = rows.collect::<Result<_, _>>()?;
    rows.into_iter()
        .map(|(id, created_at, last_seen_at, state)| {
            Ok(LibrarySummary {
                id,
                created_at,
                last_seen_at,
                usage: usage(conn, id)?,
                quotas: library_quotas(conn, id)?.unwrap_or_default(),
                state,
                standing: standing(conn, id, config)?.unwrap_or_default(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Open registration without the proof of work.
    fn open_libraries() -> LibrariesConfig {
        LibrariesConfig {
            registration: Registration::Open,
            registration_pow: 0,
            ..LibrariesConfig::default()
        }
    }

    /// A library `handle` created at 1000.
    fn library(conn: &mut Connection, handle: &str) -> NewLibrary {
        create_library(
            conn,
            &open_libraries(),
            Registrant::default(),
            handle,
            "admin",
            1000,
        )
        .unwrap()
    }

    fn password(byte: u8) -> Password {
        Password {
            login_hash: login_hash(&[byte; 32]),
            salt: vec![byte; SALT_LEN],
            kdf: Kdf::from(&PasswordsConfig::default()),
            bundle: vec![byte; 48],
            generations: Vec::new(),
        }
    }

    /// A reader account `name` of `library` with one device, made through an invite.
    fn member(conn: &mut Connection, library: i64, name: &str, now: i64) -> NewDevice {
        let (secret, _, _) = create_member_invite(
            conn,
            library,
            None,
            b"p",
            7,
            &InviteRules::members(MAX_LIBRARY_ACCOUNTS),
            now,
        )
        .unwrap();
        let password = password(1);
        let redeem = Redeem {
            name: Some(name),
            password: &password,
            device_name: None,
            remove_device: None,
        };
        redeem_invite(conn, &secret, &redeem, 5, now).unwrap()
    }

    /// V11: a library, account or device made after the newest one was deleted gets a
    /// number of its own, never the deleted one's (what the hub keeps by number, in
    /// memory and in the operator log, would pass to it).
    #[test]
    fn numbers_of_deleted_libraries_accounts_and_devices_are_never_given_again() {
        let mut conn = open_in_memory();
        library(&mut conn, "first");
        let second = library(&mut conn, "second");
        let reader = member(&mut conn, second.library, "olga", 1000);
        let extra = add_device(&conn, reader.account, 0, None, None, 1000).unwrap();
        assert!(
            delete_library(&mut conn, second.library, 1100)
                .unwrap()
                .is_some()
        );

        let third = library(&mut conn, "third");
        let next = member(&mut conn, third.library, "anna", 1200);
        assert!(third.library > second.library);
        assert!(third.owner.unwrap() > reader.account);
        assert!(next.account > third.owner.unwrap());
        assert!(next.device > extra.device);

        // An account deleted by itself does not give its number either.
        conn.execute("DELETE FROM accounts WHERE id = ?1", [next.account])
            .unwrap();
        let after = member(&mut conn, third.library, "ivan", 1300);
        assert!(after.account > next.account);
        assert!(after.device > next.device);
    }

    #[test]
    fn hub_invites_are_single_use_and_expire() {
        let mut conn = open_in_memory();
        let config = LibrariesConfig::default();
        let create = |conn: &mut Connection, code: Option<&Secret>, handle: &str, now| {
            create_library(
                conn,
                &config,
                Registrant {
                    invite: code,
                    ..Default::default()
                },
                handle,
                "admin",
                now,
            )
        };
        let err = create(&mut conn, None, "one", 0).unwrap_err();
        assert!(matches!(err, HubError::InviteRequired), "{err}");
        let code = create_hub_invite(&conn, 1, 0).unwrap();
        create(&mut conn, Some(&code), "one", 10).unwrap();
        let again = create(&mut conn, Some(&code), "two", 20);
        assert!(matches!(again, Err(HubError::InviteRequired)));
        let late = create_hub_invite(&conn, 1, 0).unwrap();
        let expired = create(&mut conn, Some(&late), "two", DAY);
        assert!(matches!(expired, Err(HubError::InviteRequired)));
    }

    #[test]
    fn max_libraries_and_handles_are_enforced() {
        let mut conn = open_in_memory();
        let config = LibrariesConfig {
            max_libraries: 2,
            ..open_libraries()
        };
        create_library(&mut conn, &config, Registrant::default(), "one", "admin", 0).unwrap();
        let err = create_library(&mut conn, &config, Registrant::default(), "one", "admin", 0)
            .unwrap_err();
        assert!(matches!(err, HubError::HandleTaken), "{err}");
        let two =
            create_library(&mut conn, &config, Registrant::default(), "two", "admin", 0).unwrap();
        let err = create_library(
            &mut conn,
            &config,
            Registrant::default(),
            "three",
            "admin",
            0,
        )
        .unwrap_err();
        assert!(matches!(err, HubError::Quota("libraries")), "{err}");
        // A changed handle frees the old one at once.
        assert!(matches!(
            set_handle(&conn, two.library, "one"),
            Err(HubError::HandleTaken)
        ));
        set_handle(&conn, two.library, "deux").unwrap();
        delete_library(&mut conn, two.library, 0).unwrap();
        create_library(&mut conn, &config, Registrant::default(), "two", "admin", 0).unwrap();
    }

    #[test]
    fn tokens_are_stored_hashed_and_tell_library_from_device() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let olga = member(&mut conn, lib.library, "olga", 1000);
        let stored: Vec<u8> = conn
            .query_row("SELECT token_hash FROM libraries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, lib.token.hash());
        let auth = |token: &Secret| authenticate(&conn, token, 1000).unwrap().map(|a| a.auth);
        assert_eq!(auth(&lib.token), Some(Auth::Library(lib.library)));
        assert_eq!(
            auth(&olga.token),
            Some(Auth::Device(DeviceAuth {
                library: lib.library,
                account: olga.account,
                device: olga.device,
                role: Role::Reader,
            }))
        );
        assert!(
            !authenticate(&conn, &olga.token, 1000)
                .unwrap()
                .unwrap()
                .read_only
        );
        set_account_state(&conn, olga.account, "suspended").unwrap();
        assert!(
            authenticate(&conn, &olga.token, 1000)
                .unwrap()
                .unwrap()
                .read_only
        );
        assert!(
            !authenticate(&conn, &lib.token, 1000)
                .unwrap()
                .unwrap()
                .read_only
        );
        set_library_state(&conn, lib.library, "suspended").unwrap();
        assert!(
            authenticate(&conn, &lib.token, 1000)
                .unwrap()
                .unwrap()
                .read_only
        );
        let unknown = Secret::generate().unwrap();
        assert_eq!(authenticate(&conn, &unknown, 1000).unwrap(), None);
    }

    #[test]
    fn last_seen_is_written_at_most_hourly() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let olga = member(&mut conn, lib.library, "olga", 1000);
        let seen = |conn: &Connection| -> (i64, i64, i64) {
            conn.query_row(
                "SELECT (SELECT last_seen_at FROM devices),
                        (SELECT last_seen_at FROM accounts WHERE role = 'reader'),
                        (SELECT last_seen_at FROM libraries)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        authenticate(&conn, &olga.token, 1000 + SEEN_INTERVAL - 1).unwrap();
        authenticate(&conn, &lib.token, 1000 + SEEN_INTERVAL - 1).unwrap();
        assert_eq!(seen(&conn), (1000, 1000, 1000));
        let later = 1000 + SEEN_INTERVAL;
        authenticate(&conn, &olga.token, later).unwrap();
        assert_eq!(seen(&conn), (later, later, 1000));
        authenticate(&conn, &lib.token, later).unwrap();
        assert_eq!(seen(&conn), (later, later, later));
    }

    /// Phase A, decision 5: authentication reads only; its marks are written later,
    /// a time never goes back and a day online is counted once.
    #[test]
    fn authentication_reads_only_and_its_marks_are_written_later() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let olga = member(&mut conn, lib.library, "olga", 1000);
        let row = |conn: &Connection| -> (i64, i64, i64, i64) {
            conn.query_row(
                "SELECT (SELECT last_seen_at FROM devices),
                        (SELECT last_seen_at FROM accounts WHERE role = 'reader'),
                        (SELECT last_seen_at FROM libraries),
                        (SELECT active_days FROM libraries)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        let before = row(&conn);
        let later = 1000 + SEEN_INTERVAL;
        conn.execute_batch("PRAGMA query_only = ON").unwrap();
        let (found, device_seen) = authenticate_seen(&conn, &olga.token, later).unwrap();
        assert!(found.is_some());
        let (found, library_seen) = authenticate_seen(&conn, &lib.token, later).unwrap();
        assert!(found.is_some());
        conn.execute_batch("PRAGMA query_only = OFF").unwrap();
        assert_eq!(row(&conn), before, "nothing written");
        assert_eq!(device_seen.devices.len(), 1);
        assert_eq!(device_seen.accounts.len(), 1);
        assert_eq!(library_seen.libraries.len(), 1);
        assert_eq!(library_seen.active_days.len(), 1);

        let mut batch = device_seen;
        batch.merge(library_seen.clone());
        write_seen(&conn, &batch).unwrap();
        let after = row(&conn);
        assert_eq!((after.0, after.1, after.2), (later, later, later));
        assert_eq!(after.3, before.3 + 1);
        // An older time and the same day again change nothing; two new days count.
        let mut old = library_seen;
        old.libraries.insert(lib.library, 1000);
        // Two days of one library between two writes count twice.
        let day = later.div_euclid(DAY);
        let mut two = SeenBatch::default();
        two.active_days.insert((lib.library, day + 1));
        let mut next_day = SeenBatch::default();
        next_day.active_days.insert((lib.library, day + 2));
        two.merge(next_day);
        old.merge(two);
        write_seen(&conn, &old).unwrap();
        assert_eq!(row(&conn), (after.0, after.1, after.2, after.3 + 2));
        write_seen(&conn, &old).unwrap();
        assert_eq!(row(&conn).3, after.3 + 2, "each day once");
        // Marks of a row since deleted change nothing either.
        let mut gone = SeenBatch::default();
        gone.devices.insert(9999, later);
        write_seen(&conn, &gone).unwrap();
        // Within the caller's transaction.
        let tx = conn.transaction().unwrap();
        let mut next = SeenBatch::default();
        next.libraries.insert(lib.library, later + 5);
        write_seen(&tx, &next).unwrap();
        tx.commit().unwrap();
        assert_eq!(row(&conn).2, later + 5);
    }

    #[test]
    fn an_invite_creates_an_account_once_and_a_taken_name_spends_nothing() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let (secret, invite_id, expires) = create_member_invite(
            &conn,
            lib.library,
            None,
            b"sealed",
            7,
            &InviteRules::members(MAX_LIBRARY_ACCOUNTS),
            0,
        )
        .unwrap();
        assert_eq!(expires, 7 * DAY);
        let preview = preview_invite(&conn, &secret, 0).unwrap();
        assert_eq!(preview.handle, "smiths");
        assert_eq!(preview.name, None);
        assert_eq!(preview.payload, b"sealed");
        let password = password(2);
        let mut redeem = Redeem {
            name: Some("admin"),
            password: &password,
            device_name: None,
            remove_device: None,
        };
        let err = redeem_invite(&mut conn, &secret, &redeem, 5, 0).unwrap_err();
        assert!(matches!(err, HubError::NameTaken), "{err}");
        redeem.name = Some("olga");
        let device = redeem_invite(&mut conn, &secret, &redeem, 5, 0).unwrap();
        assert_eq!(device.library, lib.library);
        let err = redeem_invite(&mut conn, &secret, &redeem, 5, 0).unwrap_err();
        assert!(matches!(err, HubError::InvalidSecret), "{err}");
        assert!(matches!(
            preview_invite(&conn, &secret, 0),
            Err(HubError::InvalidSecret)
        ));
        let list = members(&conn, lib.library).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            (list[0].role, list[0].name.as_str()),
            (Role::Owner, "admin")
        );
        assert!(!list[0].has_password);
        assert_eq!(list[1].name, "olga");
        assert_eq!(list[1].invite_id, Some(invite_id));
        assert_eq!(list[1].devices, 1);
        assert!(list[1].has_password);
        // The name signs in.
        let prelogin = prelogin(&conn, "olga", "smiths", &PasswordsConfig::default()).unwrap();
        assert_eq!(prelogin.salt, password.salt);
        login(&mut conn, "olga", "smiths", &[2; 32], None, None, 5, 0).unwrap();
    }

    #[test]
    fn invites_expire_and_count_against_the_library_cap() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let (late, _, _) = create_member_invite(
            &conn,
            lib.library,
            None,
            b"p",
            1,
            &InviteRules::members(MAX_LIBRARY_ACCOUNTS),
            0,
        )
        .unwrap();
        assert!(matches!(
            preview_invite(&conn, &late, DAY),
            Err(HubError::InvalidSecret)
        ));
        // The owner and the pending invites fill the library; an expired one is gone.
        for _ in 0..MAX_LIBRARY_ACCOUNTS - 1 {
            create_member_invite(
                &conn,
                lib.library,
                None,
                b"p",
                7,
                &InviteRules::members(MAX_LIBRARY_ACCOUNTS),
                DAY,
            )
            .unwrap();
        }
        let err = create_member_invite(
            &conn,
            lib.library,
            None,
            b"p",
            7,
            &InviteRules::members(MAX_LIBRARY_ACCOUNTS),
            DAY,
        )
        .unwrap_err();
        assert!(matches!(err, HubError::Quota("accounts")), "{err}");
        // A pending invite withdrawn makes room again.
        let (_, id, _) = {
            delete_member_invite(&conn, lib.library, &AccountId::new([0; 16])).unwrap();
            let first: [u8; 16] = conn
                .query_row("SELECT public_id FROM member_invites LIMIT 1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert!(delete_member_invite(&conn, lib.library, &AccountId::new(first)).unwrap());
            create_member_invite(
                &conn,
                lib.library,
                None,
                b"p",
                7,
                &InviteRules::members(MAX_LIBRARY_ACCOUNTS),
                DAY,
            )
            .unwrap()
        };
        let _ = id;
        // The owner's password is not reset by an invite.
        let err = create_member_invite(
            &conn,
            lib.library,
            Some(lib.owner.unwrap()),
            b"p",
            7,
            &InviteRules::members(MAX_LIBRARY_ACCOUNTS),
            DAY,
        )
        .unwrap_err();
        assert!(matches!(err, HubError::Forbidden(_)), "{err}");
    }

    #[test]
    fn a_reset_sets_a_new_password_and_tells_the_devices() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let olga = member(&mut conn, lib.library, "olga", 0);
        assert_eq!(password_change(&conn, olga.account).unwrap(), None);
        let (secret, _, _) = create_member_invite(
            &conn,
            lib.library,
            Some(olga.account),
            b"r",
            7,
            &InviteRules::members(MAX_LIBRARY_ACCOUNTS),
            5,
        )
        .unwrap();
        let preview = preview_invite(&conn, &secret, 5).unwrap();
        assert_eq!(preview.name.as_deref(), Some("olga"));
        let new = password(3);
        let redeem = Redeem {
            name: None,
            password: &new,
            device_name: None,
            remove_device: None,
        };
        redeem_invite(&mut conn, &secret, &redeem, 5, 9).unwrap();
        assert!(matches!(
            login(&mut conn, "olga", "smiths", &[1; 32], None, None, 5, 9),
            Err(HubError::InvalidLogin)
        ));
        login(&mut conn, "olga", "smiths", &[3; 32], None, None, 5, 9).unwrap();
        assert_eq!(
            password_change(&conn, olga.account).unwrap(),
            Some(PasswordChange {
                at: 9,
                via: "reset".into(),
                device: None
            })
        );
        // The old device stays signed in.
        assert!(authenticate(&conn, &olga.token, 9).unwrap().is_some());
    }

    #[test]
    fn unknown_addresses_get_a_stable_fake_salt() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        member(&mut conn, lib.library, "olga", 0);
        let defaults = PasswordsConfig::default();
        let fake = prelogin(&conn, "nobody", "smiths", &defaults).unwrap();
        assert_eq!(fake.salt.len(), SALT_LEN);
        assert_eq!(fake.kdf, Kdf::from(&defaults));
        assert_eq!(
            prelogin(&conn, "nobody", "smiths", &defaults).unwrap(),
            fake
        );
        assert_ne!(prelogin(&conn, "nobody", "other", &defaults).unwrap(), fake);
        // The owner without a password looks unknown too.
        let owner = prelogin(&conn, "admin", "smiths", &defaults).unwrap();
        assert_ne!(owner.salt, vec![0; SALT_LEN]);
        assert!(matches!(
            login(&mut conn, "admin", "smiths", &[0; 32], None, None, 5, 0),
            Err(HubError::InvalidLogin)
        ));
    }

    #[test]
    fn the_sixth_device_removes_one_first() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let olga = member(&mut conn, lib.library, "olga", 0);
        for _ in 0..4 {
            login(&mut conn, "olga", "smiths", &[1; 32], None, None, 5, 0).unwrap();
        }
        let err = login(&mut conn, "olga", "smiths", &[1; 32], None, None, 5, 0).unwrap_err();
        let HubError::DeviceLimit(list) = err else {
            panic!("{err}")
        };
        assert_eq!(list.len(), 5);
        // Removing a device of another account is refused and removes nothing.
        let other = member(&mut conn, lib.library, "ivan", 0);
        let err = login(
            &mut conn,
            "olga",
            "smiths",
            &[1; 32],
            None,
            Some(other.device),
            5,
            0,
        )
        .unwrap_err();
        assert!(matches!(err, HubError::NotFound), "{err}");
        login(
            &mut conn,
            "olga",
            "smiths",
            &[1; 32],
            None,
            Some(olga.device),
            5,
            0,
        )
        .unwrap();
        assert_eq!(devices(&conn, olga.account).unwrap().len(), 5);
        assert_eq!(authenticate(&conn, &olga.token, 0).unwrap(), None);
    }

    #[test]
    fn pairing_adds_devices_to_the_owner_within_the_limit() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let secret = create_pairing(&conn, lib.owner.unwrap(), b"slots", 0).unwrap();
        let (phone, payload) = pair(&mut conn, &secret, 1, None, None, 0).unwrap().unwrap();
        assert_eq!(phone.account, lib.owner.unwrap());
        assert_eq!(payload, b"slots");
        assert!(matches!(
            pair(&mut conn, &secret, 1, None, None, 0),
            Err(HubError::InvalidSecret)
        ));
        // At the limit: the devices and the payload, the secret kept.
        let second = create_pairing(&conn, lib.owner.unwrap(), b"more", 0).unwrap();
        let limit = pair(&mut conn, &second, 1, None, None, 0)
            .unwrap()
            .unwrap_err();
        assert_eq!(limit.devices.len(), 1);
        assert_eq!(limit.payload, b"more");
        let (tablet, _) = pair(&mut conn, &second, 1, None, Some(phone.device), 0)
            .unwrap()
            .unwrap();
        assert_eq!(
            devices(&conn, lib.owner.unwrap()).unwrap()[0].id,
            tablet.device
        );
        let late = create_pairing(&conn, lib.owner.unwrap(), b"x", 0).unwrap();
        assert!(matches!(
            pair(&mut conn, &late, 5, None, None, PAIRING_TTL),
            Err(HubError::InvalidSecret)
        ));
    }

    /// The owner of a library `handle` inserted at `now` as the schemas before V5 have
    /// it.
    struct OldLibrary {
        library: i64,
        owner: i64,
    }

    fn old_library(conn: &Connection, handle: &str, now: i64) -> OldLibrary {
        conn.execute(
            "INSERT INTO libraries (public_id, handle, token_hash, created_at, last_seen_at)
             VALUES (randomblob(16), ?1, randomblob(32), ?2, ?2)",
            params![handle, now],
        )
        .unwrap();
        let library = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO accounts (library_id, public_id, name, role, created_at, last_seen_at)
             VALUES (?1, randomblob(16), 'admin', 'owner', ?2, ?2)",
            params![library, now],
        )
        .unwrap();
        OldLibrary {
            library,
            owner: conn.last_insert_rowid(),
        }
    }

    #[test]
    fn the_probation_cap_never_lifts_a_smaller_quota() {
        assert_eq!(probation_bytes(0, 256), 256);
        assert_eq!(probation_bytes(1000, 256), 256);
        assert_eq!(probation_bytes(100, 256), 100);
        assert_eq!(probation_bytes(100, 0), 100);
        assert_eq!(probation_bytes(0, 0), 0);
    }

    #[test]
    fn version_5_marks_used_libraries_and_fills_skeletons() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..4]).unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        let used = old_library(&conn, "smiths", 1000);
        conn.execute(
            "INSERT INTO devices (account_id, token_hash, created_at, last_seen_at)
             VALUES (?1, x'01', 1000, 1000)",
            [used.owner],
        )
        .unwrap();
        let unused = old_library(&conn, "jones", 2000);
        migrate(&mut conn).unwrap();
        let row = |library: i64| -> (Option<i64>, String) {
            conn.query_row(
                "SELECT first_used_at, handle_skeleton FROM libraries WHERE id = ?1",
                [library],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(row(used.library), (Some(1000), handle_skeleton("smiths")));
        assert_eq!(row(unused.library), (None, handle_skeleton("jones")));
        // A lookalike of an old handle is refused.
        let err = create_library(
            &mut conn,
            &open_libraries(),
            Registrant::default(),
            "sm1ths",
            "admin",
            3000,
        )
        .unwrap_err();
        assert!(matches!(err, HubError::HandleTaken), "{err}");
    }

    #[test]
    fn version_3_migrates_a_hub_with_data() {
        // A hub of Phase 41 (V3 schema 2) with an owner password, a pairing and records
        // of the old kinds and of the new.
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..2]).unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        let lib = old_library(&conn, "smiths", 1000);
        conn.execute(
            "UPDATE accounts SET login_hash = x'01', salt = x'02', kdf_memory = 19456,
                 kdf_iterations = 2, bundle = x'0303' WHERE id = ?1",
            [lib.owner],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pairings (secret_hash, account_id, expires_at) VALUES (x'aa', ?1, 9)",
            [lib.owner],
        )
        .unwrap();
        for (n, kind) in ["shelf_item", "annotation", "position", "library_key"]
            .iter()
            .enumerate()
        {
            conn.execute(
                "INSERT INTO records (account_id, kind, record_id, seq, data, updated_at)
                 VALUES (?1, ?2, 'r', ?3, x'00112233', 1)",
                params![lib.owner, kind, n as i64 + 1],
            )
            .unwrap();
        }

        migrate(&mut conn).unwrap();
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as u32);
        let (rev, restore): (i64, Option<i64>) = conn
            .query_row(
                "SELECT bundle_rev, restore_seq FROM accounts WHERE id = ?1",
                [lib.owner],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((rev, restore), (0, None));
        let pairings: i64 = conn
            .query_row("SELECT count(*) FROM pairings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pairings, 0);
        let kinds: Vec<String> = conn
            .prepare("SELECT kind FROM records")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(kinds, ["library_key"]);
        // The byte count follows the deleted records.
        let (counted, actual): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT bytes FROM hub_bytes),
                        (SELECT coalesce(sum(length(data)), 0) FROM records)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(counted, actual);
        // And the new pairing works.
        let secret = create_pairing(&conn, lib.owner, b"slots", 0).unwrap();
        assert!(pair(&mut conn, &secret, 5, None, None, 0).unwrap().is_ok());
    }

    #[test]
    fn a_bundle_change_names_the_revision_it_read() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let password = Password {
            login_hash: login_hash(&[1; 32]),
            salt: vec![1; SALT_LEN],
            kdf: Kdf {
                memory_kib: 19 * 1024,
                iterations: 2,
            },
            bundle: vec![1; 40],
            generations: Vec::new(),
        };
        set_password(
            &conn,
            lib.owner.unwrap(),
            &password,
            "library",
            None,
            None,
            0,
        )
        .unwrap();
        let (_, bundle) = bundle(&conn, lib.owner.unwrap()).unwrap();
        assert!(matches!(
            set_password(
                &conn,
                lib.owner.unwrap(),
                &password,
                "device",
                None,
                Some(bundle.rev + 1),
                0
            ),
            Err(HubError::BundleChanged)
        ));
        set_password(
            &conn,
            lib.owner.unwrap(),
            &password,
            "device",
            None,
            Some(bundle.rev),
            0,
        )
        .unwrap();
        assert_eq!(
            super::bundle(&conn, lib.owner.unwrap()).unwrap().1.rev,
            bundle.rev + 1
        );
    }

    #[test]
    fn names_change_within_the_library_and_the_owner_cannot_be_deleted() {
        let mut conn = open_in_memory();
        let one = library(&mut conn, "smiths");
        let two = library(&mut conn, "joneses");
        let olga = member(&mut conn, one.library, "olga", 0);
        member(&mut conn, one.library, "ivan", 0);
        member(&mut conn, two.library, "olga", 0);
        assert!(matches!(
            delete_account(&conn, one.owner.unwrap(), 2000),
            Err(HubError::Forbidden(_))
        ));
        delete_account(&conn, olga.account, 2000).unwrap();
        assert_eq!(authenticate(&conn, &olga.token, 0).unwrap(), None);
    }

    #[test]
    fn a_failed_upload_releases_its_reservation() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let id = PublicationId::new([3; 16]);
        let quotas = QuotaRules::default();
        let first = reserve_blob(
            &mut conn,
            lib.library,
            &id,
            BlobPath::Part(0),
            10,
            &quotas,
            0,
            0,
        )
        .unwrap();
        assert!(first.created);
        // A replacement that fails restores the old size; a new blob that fails is
        // dropped together with the publication it created.
        let second = reserve_blob(
            &mut conn,
            lib.library,
            &id,
            BlobPath::Part(0),
            99,
            &quotas,
            0,
            0,
        )
        .unwrap();
        release_blob(&conn, second, BlobPath::Part(0)).unwrap();
        assert_eq!(usage(&conn, lib.library).unwrap().bytes, 10);
        release_blob(&conn, first, BlobPath::Part(0)).unwrap();
        assert_eq!(usage(&conn, lib.library).unwrap().publications, 0);
    }

    fn change(id: &str, data: &[u8]) -> RecordChange {
        RecordChange {
            kind: "annotation".into(),
            id: id.into(),
            data: Some(data.to_vec()),
            base: None,
        }
    }

    /// A push based on an older version than the one here is refused alone, takes no
    /// sequence number and is in no quota (V3 Phase 53.6).
    #[test]
    fn a_change_based_on_an_older_version_is_refused_alone() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let account = lib.owner.unwrap();
        let based = |id: &str, data: Option<&[u8]>, base: i64| RecordChange {
            data: data.map(<[u8]>::to_vec),
            base: Some(base),
            ..change(id, b"")
        };
        let mut push = |changes: &[RecordChange], max_bytes: u64| {
            let mut rules = QuotaRules::default();
            rules.quotas.max_bytes = max_bytes;
            push_records(&mut conn, lib.library, account, changes, &rules, 0, 5)
        };
        // New records: base 0, and any base without a row.
        let new = [based("a", Some(b"a1"), 0), based("b", Some(b"b1"), 7)];
        assert_eq!(push(&new, 0).unwrap(), [Some(1), Some(2)]);
        // Base 0 on a record that exists; the others of the batch go.
        let mixed = [
            based("a", Some(b"late"), 0),
            based("b", Some(b"b2"), 2),
            based("c", Some(b"c1"), 2),
        ];
        assert_eq!(push(&mixed, 0).unwrap(), [None, Some(3), Some(4)]);
        // The same bytes again, whatever the base: the kept number, nothing written.
        assert_eq!(push(&[based("b", Some(b"b2"), 0)], 0).unwrap(), [Some(3)]);
        // Deletions by the same rule, and a deleted row like any other.
        assert_eq!(push(&[based("b", None, 2)], 0).unwrap(), [None]);
        assert_eq!(push(&[based("b", None, 3)], 0).unwrap(), [Some(5)]);
        assert_eq!(push(&[based("b", None, 0)], 0).unwrap(), [Some(5)]);
        assert_eq!(push(&[based("b", Some(b"b3"), 3)], 0).unwrap(), [None]);
        assert_eq!(push(&[based("b", Some(b"b3"), 5)], 0).unwrap(), [Some(6)]);
        // Refused alone: no quota is asked, even a full one.
        assert_eq!(push(&[based("a", Some(b"long"), 0)], 1).unwrap(), [None]);
        // Without a base as before: applied in any case, the same bytes too.
        assert_eq!(push(&[change("a", b"a2")], 0).unwrap(), [Some(7)]);
        assert_eq!(push(&[change("a", b"a2")], 0).unwrap(), [Some(8)]);
        let (records, _) = pull_records(&conn, account, 0, 10, true).unwrap();
        let kept: Vec<_> = (records.iter())
            .map(|r| (r.id.as_str(), r.seq, r.data.as_deref()))
            .collect();
        assert_eq!(
            kept,
            [
                ("c", 4, Some(&b"c1"[..])),
                ("b", 6, Some(&b"b3"[..])),
                ("a", 8, Some(&b"a2"[..])),
            ]
        );
    }

    /// A pull pages by `limit` and never makes SQLite prepare its statement again (a
    /// bound `LIMIT ?` did at every run: the load test of 2026-12-11).
    #[test]
    fn pulls_page_without_preparing_the_statement_again() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let changes: Vec<_> = (0..5).map(|n| change(&format!("a{n}"), b"x")).collect();
        push_records(
            &mut conn,
            lib.library,
            lib.owner.unwrap(),
            &changes,
            &QuotaRules::default(),
            0,
            5,
        )
        .unwrap();
        let (page, more) = pull_records(&conn, lib.owner.unwrap(), 0, 2, true).unwrap();
        assert_eq!(page.iter().map(|r| r.seq).collect::<Vec<_>>(), [1, 2]);
        assert!(more);
        let (page, more) = pull_records(&conn, lib.owner.unwrap(), 2, 3, true).unwrap();
        assert_eq!(page.iter().map(|r| r.seq).collect::<Vec<_>>(), [3, 4, 5]);
        assert!(!more);
        let (page, more) = pull_records(&conn, lib.owner.unwrap(), 5, 3, false).unwrap();
        assert!(page.is_empty() && !more);
        let stmt = conn.prepare_cached(PULL_RECORDS).unwrap();
        assert_eq!(
            stmt.get_status(rusqlite::StatementStatus::RePrepare),
            0,
            "prepared again"
        );
    }

    #[test]
    fn deleted_records_stay_as_tombstones_with_a_new_seq() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let quotas = QuotaRules::default();
        let tombstone = RecordChange {
            data: None,
            ..change("a1", b"")
        };
        let seqs = push_records(
            &mut conn,
            lib.library,
            lib.owner.unwrap(),
            &[change("a1", b"x"), tombstone],
            &quotas,
            0,
            5,
        )
        .unwrap();
        assert_eq!(seqs, [Some(1), Some(2)]);
        let (records, more) = pull_records(&conn, lib.owner.unwrap(), 0, 10, true).unwrap();
        assert!(!more);
        assert_eq!(records.len(), 1);
        assert_eq!((records[0].seq, records[0].data.as_ref()), (2, None));
    }

    #[test]
    fn a_library_quota_overrides_the_hub_value_for_all_its_accounts() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let olga = member(&mut conn, lib.library, "olga", 0);
        let defaults = QuotaRules::from(QuotasConfig {
            max_bytes: 10,
            max_publications: 1,
            max_devices: 5,
        });
        let push = |conn: &mut Connection, account: i64, id: &str, len: usize| {
            push_records(
                conn,
                lib.library,
                account,
                &[change(id, &vec![0; len])],
                &defaults,
                0,
                0,
            )
        };
        push(&mut conn, lib.owner.unwrap(), "a", 6).unwrap();
        assert!(matches!(
            push(&mut conn, olga.account, "a", 6),
            Err(HubError::Quota("bytes"))
        ));
        let own = LibraryQuotas {
            max_bytes: Some(0),
            ..LibraryQuotas::default()
        };
        assert!(set_library_quotas(&conn, lib.library, &own).unwrap());
        assert!(!set_library_quotas(&conn, 999, &own).unwrap());
        assert_eq!(
            effective_quotas(&conn, lib.library, &defaults, 0).unwrap(),
            QuotasConfig {
                max_bytes: 0,
                max_publications: 1,
                max_devices: 5,
            }
        );
        push(&mut conn, olga.account, "a", 6).unwrap();
        let summary = &libraries(&conn, &LibrariesConfig::default()).unwrap()[0];
        assert_eq!(summary.quotas, own);
        assert_eq!(summary.usage.bytes, 12);
        assert_eq!(summary.usage.accounts, 2);
        assert_eq!(library_quotas(&conn, 999).unwrap(), None);
    }

    #[test]
    fn a_full_hub_refuses_growth_only() {
        let mut conn = open_in_memory();
        let one = library(&mut conn, "one");
        let two = library(&mut conn, "two");
        let quotas = QuotaRules::default();
        let id = PublicationId::new([4; 16]);
        reserve_blob(
            &mut conn,
            one.library,
            &id,
            BlobPath::Part(0),
            60,
            &quotas,
            100,
            0,
        )
        .unwrap();
        let push = |conn: &mut Connection, changes: &[RecordChange]| {
            push_records(
                conn,
                two.library,
                two.owner.unwrap(),
                changes,
                &quotas,
                100,
                0,
            )
        };
        push(&mut conn, &[change("a", &[0; 40])]).unwrap();
        assert_eq!(total_bytes(&conn).unwrap(), 100);
        let err = push(&mut conn, &[change("b", &[0; 1])]).unwrap_err();
        assert!(matches!(err, HubError::Full), "{err}");
        let err = reserve_blob(
            &mut conn,
            one.library,
            &id,
            BlobPath::Part(1),
            1,
            &quotas,
            100,
            0,
        )
        .unwrap_err();
        assert!(matches!(err, HubError::Full), "{err}");
        // Not growing: a replaced blob of the same size, a smaller record, a deletion.
        reserve_blob(
            &mut conn,
            one.library,
            &id,
            BlobPath::Part(0),
            60,
            &quotas,
            100,
            0,
        )
        .unwrap();
        push(&mut conn, &[change("a", &[0; 10])]).unwrap();
        let tombstone = RecordChange {
            data: None,
            ..change("a", &[])
        };
        push(&mut conn, &[tombstone]).unwrap();
        assert_eq!(total_bytes(&conn).unwrap(), 60);
    }

    #[test]
    fn idle_members_and_libraries_expire_by_their_own_requests() {
        let mut conn = open_in_memory();
        // `library` creates both at 1000.
        let idle = library(&mut conn, "idle");
        let active = library(&mut conn, "active");
        let olga = member(&mut conn, active.library, "olga", 1000);
        let ivan = member(&mut conn, active.library, "ivan", 1000);
        let id = PublicationId::new([5; 16]);
        let quotas = QuotaRules::default();
        reserve_blob(
            &mut conn,
            idle.library,
            &id,
            BlobPath::Part(0),
            5,
            &quotas,
            0,
            1000,
        )
        .unwrap();
        let later = 1000 + 30 * DAY;
        // The library token keeps the library and its owner alive, not a member; a
        // member's own device keeps them.
        authenticate(&conn, &active.token, later).unwrap().unwrap();
        authenticate(&conn, &ivan.token, later).unwrap().unwrap();
        assert!(
            expire_libraries(&mut conn, 0, later + DAY, 10)
                .unwrap()
                .is_empty()
        );
        let expired = expire_libraries(&mut conn, 30, later, 10).unwrap();
        assert_eq!(expired.libraries, [idle.library]);
        assert_eq!(expired.accounts, [olga.account]);
        assert_eq!(expired.publications, [id]);
        assert_eq!(authenticate(&conn, &idle.token, later).unwrap(), None);
        assert_eq!(authenticate(&conn, &olga.token, later).unwrap(), None);
        assert_eq!(total_bytes(&conn).unwrap(), 0);
        let left: Vec<String> = members(&conn, active.library)
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(left, ["admin", "ivan"]);
        // A library whose only sign of life is a member's device stays.
        let much_later = later + 30 * DAY;
        authenticate(&conn, &ivan.token, much_later)
            .unwrap()
            .unwrap();
        let expired = expire_libraries(&mut conn, 30, much_later, 10).unwrap();
        assert!(expired.is_empty(), "{expired:?}");
    }

    #[test]
    fn deleting_a_library_returns_its_publications() {
        let mut conn = open_in_memory();
        let lib = library(&mut conn, "smiths");
        let olga = member(&mut conn, lib.library, "olga", 0);
        let id = PublicationId::new([6; 16]);
        reserve_blob(
            &mut conn,
            lib.library,
            &id,
            BlobPath::Part(0),
            5,
            &QuotaRules::default(),
            0,
            0,
        )
        .unwrap();
        assert_eq!(
            delete_library(&mut conn, lib.library, 0).unwrap(),
            Some(vec![id])
        );
        assert_eq!(delete_library(&mut conn, lib.library, 0).unwrap(), None);
        assert!(
            libraries(&conn, &LibrariesConfig::default())
                .unwrap()
                .is_empty()
        );
        assert_eq!(authenticate(&conn, &olga.token, 0).unwrap(), None);
        let accounts: i64 = conn
            .query_row("SELECT count(*) FROM accounts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(accounts, 0);
    }

    /// The bytes of all blobs and records, summed over every row.
    fn summed_bytes(conn: &Connection) -> u64 {
        conn.query_row(
            "SELECT coalesce((SELECT sum(size) FROM blobs), 0)
                  + coalesce((SELECT sum(length(data)) FROM records), 0)",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as u64
    }

    #[test]
    fn the_byte_counter_follows_every_change() {
        let mut conn = open_in_memory();
        let one = library(&mut conn, "one");
        let two = library(&mut conn, "two");
        let olga = member(&mut conn, two.library, "olga", 0);
        let quotas = QuotaRules::default();
        let check = |conn: &Connection, expected: u64| {
            assert_eq!(total_bytes(conn).unwrap(), expected);
            assert_eq!(summed_bytes(conn), expected);
        };
        let reserve = |conn: &mut Connection, library: i64, id: &PublicationId, n: u32, size| {
            reserve_blob(conn, library, id, BlobPath::Part(n), size, &quotas, 0, 0).unwrap()
        };
        let push = |conn: &mut Connection, changes: &[RecordChange]| {
            push_records(conn, two.library, olga.account, changes, &quotas, 0, 0).unwrap();
        };
        let a = PublicationId::new([1; 16]);
        let b = PublicationId::new([2; 16]);
        check(&conn, 0);
        reserve(&mut conn, one.library, &a, 0, 10);
        reserve(&mut conn, one.library, &a, 1, 20);
        check(&conn, 30);
        reserve(&mut conn, one.library, &a, 0, 15);
        reserve(&mut conn, one.library, &a, 1, 5);
        check(&conn, 20);
        let new = reserve(&mut conn, one.library, &a, 2, 7);
        release_blob(&conn, new, BlobPath::Part(2)).unwrap();
        let replaced = reserve(&mut conn, one.library, &a, 0, 100);
        release_blob(&conn, replaced, BlobPath::Part(0)).unwrap();
        check(&conn, 20);
        push(&mut conn, &[change("x", &[0; 8]), change("y", &[0; 4])]);
        check(&conn, 32);
        push(&mut conn, &[change("x", &[0; 3])]);
        check(&conn, 27);
        let tombstone = RecordChange {
            data: None,
            ..change("y", &[])
        };
        push(&mut conn, &[tombstone]);
        check(&conn, 23);
        push(&mut conn, &[change("y", &[0; 6])]);
        check(&conn, 29);
        // Deletions through foreign key cascades: a publication, an account, a library.
        reserve(&mut conn, two.library, &b, 0, 50);
        check(&conn, 79);
        delete_publication(&conn, two.library, &b).unwrap();
        check(&conn, 29);
        delete_library(&mut conn, one.library, 0).unwrap();
        check(&conn, 9);
        delete_account(&conn, olga.account, 2000).unwrap();
        check(&conn, 0);
    }

    /// The counters of V15 against `usage()`'s sums, for every library.
    fn check_counters(conn: &Connection, step: &str) {
        let libraries: Vec<i64> = conn
            .prepare("SELECT id FROM libraries")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for library in libraries {
            let summed = usage(conn, library).unwrap();
            assert_eq!(
                (
                    library_bytes(conn, library).unwrap(),
                    library_publications(conn, library).unwrap()
                ),
                (summed.bytes, summed.publications),
                "library {library} after {step}"
            );
        }
    }

    /// Phase A: every kind of change, in a random order, refusals (rolled back)
    /// included, keeps each library's counters equal to the sums.
    #[test]
    fn the_usage_counters_follow_every_change() {
        let mut conn = open_in_memory();
        // Small quotas, so some changes are refused and rolled back.
        let rules = QuotaRules::from(QuotasConfig {
            max_bytes: 4000,
            max_publications: 5,
            ..QuotasConfig::default()
        });
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut libraries: Vec<(i64, i64)> = Vec::new();
        let mut members: Vec<(i64, i64)> = Vec::new();
        let mut made = 0;
        for step in 0..3000 {
            if libraries.len() < 2 || next(200) == 0 {
                made += 1;
                let lib = library(&mut conn, &format!("lib{made}"));
                libraries.push((lib.library, lib.owner.unwrap()));
            }
            let (library, owner) = libraries[next(libraries.len() as u64) as usize];
            let id = PublicationId::new([next(8) as u8 + 1; 16]);
            let size = next(600);
            let op = next(11);
            let what = match op {
                0..=2 => {
                    let path = BlobPath::Part(next(4) as u32);
                    let reserved = reserve_blob(&mut conn, library, &id, path, size, &rules, 0, 0);
                    if let Ok(reservation) = reserved
                        && next(4) == 0
                    {
                        release_blob(&conn, reservation, path).unwrap();
                    }
                    "a blob"
                }
                3 => {
                    let _ = delete_publication(&conn, library, &id);
                    "a deleted publication"
                }
                4 => {
                    let path = format!("c/{}", next(3));
                    let data = vec![0u8; size as usize];
                    let _ = put_catalog_blob(&mut conn, library, &path, &data, &rules, 0, 0);
                    "a catalog blob"
                }
                5 => {
                    let _ = delete_catalog_blob(&conn, library, &format!("c/{}", next(3)));
                    "a deleted catalog blob"
                }
                6 | 7 => {
                    let account = match next(3) {
                        0 => owner,
                        _ => match members.iter().find(|m| m.0 == library) {
                            Some(m) => m.1,
                            None => {
                                made += 1;
                                let m = member(&mut conn, library, &format!("m{made}"), 0);
                                members.push((library, m.account));
                                m.account
                            }
                        },
                    };
                    let id = format!("r{}", next(5));
                    let record = if next(4) == 0 {
                        RecordChange {
                            data: None,
                            ..change(&id, &[])
                        }
                    } else {
                        change(&id, &vec![7u8; next(300) as usize])
                    };
                    let _ = push_records(&mut conn, library, account, &[record], &rules, 0, 0);
                    "a record"
                }
                8 => {
                    if let Some(at) = members.iter().position(|m| m.0 == library) {
                        let (_, account) = members.remove(at);
                        if next(2) == 0 {
                            delete_account(&conn, account, 2000).unwrap();
                        } else {
                            let changes = [change("restored", &[1u8; 40])];
                            let _ = restore_records(
                                &mut conn,
                                library,
                                account,
                                "shelf_item",
                                &changes,
                                &rules,
                                0,
                                0,
                            );
                            members.push((library, account));
                        }
                    }
                    "an account"
                }
                9 => {
                    let _ = expire(&conn, 1, 10 * DAY, 2);
                    "expiry"
                }
                _ => {
                    if next(10) == 0 && libraries.len() > 2 {
                        delete_library(&mut conn, library, 0).unwrap();
                        libraries.retain(|l| l.0 != library);
                        members.retain(|m| m.0 != library);
                    }
                    "a deleted library"
                }
            };
            check_counters(&conn, &format!("step {step}: {what}"));
        }
        assert!(made > 3, "libraries were made and deleted");
    }

    /// V15 fills the counters of a hub with data from the sums.
    /// Version 16 gives every catalog blob kept a tag of its own.
    #[test]
    fn version_16_tags_the_catalog_blobs_kept() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..15]).unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        let one = library(&mut conn, "one");
        let two = library(&mut conn, "two");
        for (library, path) in [
            (one.library, "index"),
            (one.library, "c/0"),
            (two.library, "index"),
        ] {
            conn.execute(
                "INSERT INTO catalog_blobs (library_id, path, size, data, updated_at)
                 VALUES (?1, ?2, 1, x'00', 0)",
                params![library, path],
            )
            .unwrap();
        }
        migrations::apply(&mut conn, MIGRATIONS).unwrap();
        let tags: Vec<Vec<u8>> = conn
            .prepare("SELECT tag FROM catalog_blobs")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(tags.len(), 3);
        assert!(tags.iter().all(|t| t.len() == 16));
        assert_eq!(
            tags.iter().collect::<std::collections::HashSet<_>>().len(),
            3
        );
        // A read naming the tag's ETag reads no data.
        let CatalogRead::Blob(_, etag) =
            catalog_blob_if(&conn, one.library, "index", None).unwrap()
        else {
            panic!("a blob");
        };
        assert_eq!(
            catalog_blob_if(&conn, one.library, "index", Some(&etag)).unwrap(),
            CatalogRead::NotModified(etag.clone())
        );
        assert!(matches!(
            catalog_blob_if(&conn, two.library, "index", Some(&etag)).unwrap(),
            CatalogRead::Blob(..)
        ));
    }

    /// The rows of `sql`, each as its values' debug text.
    fn dump(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |r| {
            (0..columns)
                .map(|i| Ok(format!("{:?}", r.get_ref(i)?)))
                .collect::<Result<Vec<_>, _>>()
                .map(|v| v.join("|"))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    #[test]
    fn version_21_keeps_mailboxes_tokens_and_blocks() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..20]).unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        let (one, two) = (old_library(&conn, "one", 0), old_library(&conn, "two", 0));
        conn.execute_batch(&format!(
            "INSERT INTO mailbox (library_id, record_id, kind, sender_account_id, seq, data,
               created_at, expires_at, reply_hash, sender_mail_generation, sender_mail_public)
             VALUES ({l1}, 'a', 'access_request', {a2}, 1, x'010203', 5, 50, x'aa', NULL, NULL),
                    ({l1}, 'b', 'letter', {a2}, 2, x'0405', 6, 60, NULL, 3, x'bb'),
                    ({l1}, 'c', 'access_request', {a2}, 3, NULL, 7, 70, x'cc', NULL, NULL),
                    ({l2}, 'a', 'book_request', {a1}, 1, x'06', 8, 80, NULL, NULL, NULL);
             INSERT INTO reply_tokens (hash, account_id, library_id, created_at, expires_at)
             VALUES (x'aa', {a2}, {l1}, 5, 50), (x'dd', {a1}, {l2}, 9, 90);
             INSERT INTO reply_records (token_hash, account_id, record_id)
             VALUES (x'aa', {a2}, 'r1'), (x'aa', {a2}, 'r2'), (x'dd', {a1}, 'r1');
             INSERT INTO blocks (id, blocker_library, blocker_account, blocked_account, created_at)
             VALUES (4, {l1}, NULL, {a2}, 1), (7, NULL, {a1}, {a2}, 2), (9, {l2}, NULL, {a1}, 3);",
            l1 = one.library,
            l2 = two.library,
            a1 = one.owner,
            a2 = two.owner,
        ))
        .unwrap();
        let content = |conn: &Connection| {
            [
                "SELECT library_id, record_id, kind, sender_account_id, seq, data, created_at,
                        expires_at, reply_hash, sender_mail_generation, sender_mail_public
                 FROM mailbox ORDER BY 1, 2",
                "SELECT hash, account_id, library_id, created_at, expires_at
                 FROM reply_tokens ORDER BY 1",
                "SELECT * FROM reply_records ORDER BY 1, 3",
                "SELECT id, blocker_library, blocker_account, blocked_account, pattern, created_at
                 FROM blocks ORDER BY 1",
                "SELECT * FROM hub_bytes",
            ]
            .map(|sql| dump(conn, sql))
        };
        let names = |conn: &Connection| {
            dump(
                conn,
                "SELECT type, name, tbl_name FROM sqlite_schema ORDER BY 1, 2",
            )
        };
        // The definitions of indexes and triggers, without the line breaks.
        let definitions = |conn: &Connection| -> Vec<String> {
            dump(
                conn,
                "SELECT name, CAST(sql AS TEXT) FROM sqlite_schema
                 WHERE type IN ('index', 'trigger') AND sql IS NOT NULL
                   AND name <> 'mailbox_open_request' ORDER BY 1",
            )
        };
        let definitions_before = definitions(&conn);
        let (before, names_before) = (content(&conn), names(&conn));
        assert_eq!(before.each_ref().map(Vec::len), [4, 2, 3, 3, 1]);
        migrate(&mut conn).unwrap();
        assert_eq!(content(&conn), before);
        // Every table, index and trigger of before is there, and no working table.
        let names_after = names(&conn);
        for name in &names_before {
            assert!(names_after.contains(name), "{name}");
        }
        assert!(!names_after.iter().any(|n| n.contains("new_")));
        let definitions_after = definitions(&conn);
        for definition in &definitions_before {
            assert!(definitions_after.contains(definition), "{definition}");
        }
        let takes_remote = "SELECT DISTINCT takes_remote FROM libraries";
        assert_eq!(dump(&conn, takes_remote), ["Integer(0)"]);
        assert!(
            conn.execute("UPDATE libraries SET takes_remote = 2", [])
                .is_err()
        );
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");

        // The triggers count once.
        let bytes = |conn: &Connection| -> i64 {
            conn.query_row("SELECT bytes FROM hub_bytes", [], |r| r.get(0))
                .unwrap()
        };
        let run = |sql: &str| conn.execute(sql, []);
        let start = bytes(&conn);
        assert_eq!(start, 6);
        run("INSERT INTO peers (id, name) VALUES (1, 'b.example')").unwrap();
        run(
            "INSERT INTO remote_accounts (id, peer_id, account, library, address, seen_at)
             VALUES (1, 1, x'01', x'02', 'eve.far', 1)",
        )
        .unwrap();
        let foreign = |id: &str, seq: i64| {
            run(&format!(
                "INSERT INTO mailbox (library_id, record_id, kind, sender_remote, seq, data,
                                      created_at, expires_at)
                 VALUES ({}, '{id}', 'access_request', 1, {seq}, x'0708', 1, 99)",
                one.library
            ))
        };
        foreign("d", 4).unwrap();
        assert_eq!(bytes(&conn), start + 2);
        // One open request per sender, theirs and ours.
        assert!(foreign("e", 5).is_err());
        run("UPDATE mailbox SET data = NULL WHERE record_id = 'd'").unwrap();
        assert_eq!(bytes(&conn), start);
        foreign("e", 5).unwrap();
        let (l1, l2, a1, a2) = (one.library, two.library, one.owner, two.owner);
        for sql in [
            // A second open request of an account of this hub.
            format!(
                "INSERT INTO mailbox (library_id, record_id, kind, sender_account_id, seq, data,
                                      created_at, expires_at)
                 VALUES ({l1}, 'f', 'access_request', {a2}, 6, x'00', 1, 99)"
            ),
            // Both senders, or none.
            format!(
                "INSERT INTO mailbox (library_id, record_id, kind, sender_account_id,
                                      sender_remote, seq, created_at, expires_at)
                 VALUES ({l1}, 'f', 'letter', {a2}, 1, 6, 1, 99)"
            ),
            format!(
                "INSERT INTO mailbox (library_id, record_id, kind, seq, created_at, expires_at)
                 VALUES ({l1}, 'f', 'letter', 6, 1, 99)"
            ),
            // A token between two other hubs, and a library without its hub.
            "INSERT INTO reply_tokens (hash, remote_account, library_peer, remote_library,
                                       created_at, expires_at) VALUES (x'01', 1, 1, x'02', 1, 9)"
                .into(),
            format!(
                "INSERT INTO reply_tokens (hash, account_id, remote_library, created_at,
                                           expires_at) VALUES (x'01', {a1}, x'02', 1, 9)"
            ),
            // A block of nobody, and one twice.
            format!("INSERT INTO blocks (blocker_library, created_at) VALUES ({l1}, 1)"),
            format!(
                "INSERT INTO blocks (blocker_library, blocked_account, created_at)
                 VALUES ({l1}, {a2}, 1)"
            ),
        ] {
            assert!(run(&sql).is_err(), "{sql}");
        }
        for sql in [
            format!(
                "INSERT INTO reply_tokens (hash, remote_account, library_id, created_at,
                                           expires_at) VALUES (x'01', 1, {l1}, 1, 9)"
            ),
            format!(
                "INSERT INTO reply_tokens (hash, account_id, library_peer, remote_library,
                                           created_at, expires_at)
                 VALUES (x'02', {a1}, 1, x'02', 1, 9)"
            ),
            format!(
                "INSERT INTO blocks (blocker_library, blocked_remote, created_at)
                 VALUES ({l1}, 1, 1)"
            ),
        ] {
            run(&sql).unwrap();
        }
        assert!(
            run(&format!(
                "INSERT INTO blocks (blocker_library, blocked_remote, created_at)
                 VALUES ({l1}, 1, 1)"
            ))
            .is_err()
        );
        run(&format!(
            "INSERT INTO blocks (blocker_account, blocked_remote, created_at)
             VALUES ({a1}, 1, 1)"
        ))
        .unwrap();
        assert!(
            run(&format!(
                "INSERT INTO blocks (blocker_account, blocked_remote, created_at)
                 VALUES ({a1}, 1, 1)"
            ))
            .is_err()
        );
        // What refers to a hub goes with it, also through its people.
        run("DELETE FROM peers").unwrap();
        assert!(dump(&conn, "SELECT 1 FROM remote_accounts").is_empty());
        // `d`, `e`, the tokens x'01' and x'02' and both blocks.
        assert_eq!(content(&conn).each_ref().map(Vec::len), [4, 2, 3, 3, 1]);
        // What refers to an account, also through the kept `reply_records`.
        run(&format!("DELETE FROM accounts WHERE id = {a2}")).unwrap();
        let left = content(&conn);
        assert_eq!(left.each_ref().map(Vec::len), [1, 1, 1, 1, 1]);
        assert_eq!(bytes(&conn), 1);
        run(&format!("DELETE FROM libraries WHERE id = {l2}")).unwrap();
        assert_eq!(content(&conn).each_ref().map(Vec::len), [0, 0, 0, 0, 1]);
        assert_eq!(bytes(&conn), 0);
        assert!(dump(&conn, "PRAGMA foreign_key_check").is_empty());
    }

    #[test]
    fn version_15_fills_the_counters_from_the_sums() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::storage::configure(&conn).unwrap();
        migrations::apply(&mut conn, &MIGRATIONS[..14]).unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        let rules = QuotaRules::default();
        let one = library(&mut conn, "one");
        let two = library(&mut conn, "two");
        // Written as the schema of version 14 has it (no held names yet).
        conn.execute(
            "INSERT INTO accounts (library_id, public_id, name, role, created_at, last_seen_at)
             VALUES (?1, randomblob(16), 'olga', 'reader', 0, 0)",
            [two.library],
        )
        .unwrap();
        let olga = conn.last_insert_rowid();
        let a = PublicationId::new([1; 16]);
        let b = PublicationId::new([2; 16]);
        reserve_blob(
            &mut conn,
            one.library,
            &a,
            BlobPath::Part(0),
            10,
            &rules,
            0,
            0,
        )
        .unwrap();
        reserve_blob(
            &mut conn,
            one.library,
            &b,
            BlobPath::Part(0),
            20,
            &rules,
            0,
            0,
        )
        .unwrap();
        // Written as the schema of version 14 has it (no tag yet).
        conn.execute(
            "INSERT INTO catalog_blobs (library_id, path, size, data, updated_at)
             VALUES (?1, 'index', 7, zeroblob(7), 0)",
            [two.library],
        )
        .unwrap();
        push_records(
            &mut conn,
            two.library,
            olga,
            &[change("x", &[0; 5])],
            &rules,
            0,
            0,
        )
        .unwrap();

        migrate(&mut conn).unwrap();
        assert_eq!(library_bytes(&conn, one.library).unwrap(), 30);
        assert_eq!(library_publications(&conn, one.library).unwrap(), 2);
        assert_eq!(library_bytes(&conn, two.library).unwrap(), 12);
        assert_eq!(library_publications(&conn, two.library).unwrap(), 0);
        assert_eq!(library_bytes(&conn, 999).unwrap(), 0, "no such library");
        check_counters(&conn, "the migration");
    }

    #[test]
    fn a_new_database_is_marked_as_a_v3_hubs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        let mut conn = open(&path).unwrap();
        let id: i32 = conn
            .pragma_query_value(None, "application_id", |r| r.get(0))
            .unwrap();
        assert_eq!(id, APPLICATION_ID);
        library(&mut conn, "smiths");
        drop(conn);
        let conn = open(&path).unwrap();
        assert_eq!(
            libraries(&conn, &LibrariesConfig::default()).unwrap().len(),
            1,
            "opened again, data kept"
        );
    }

    #[test]
    fn a_database_that_is_not_a_v3_hubs_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        // A V2 hub (schema version 5, no application id) and another program's
        // database (a table, version 0) alike.
        for (name, sql) in [
            (
                "v2.sqlite",
                "CREATE TABLE libraries (id INTEGER); PRAGMA user_version = 5;",
            ),
            ("other.sqlite", "CREATE TABLE notes (id INTEGER);"),
        ] {
            let path = dir.path().join(name);
            crate::storage::open_wal(&path)
                .unwrap()
                .execute_batch(sql)
                .unwrap();
            assert!(
                matches!(open(&path), Err(HubError::OtherDatabase)),
                "{name}"
            );
        }
    }

    #[test]
    fn expiry_deletes_at_most_its_limit_per_call() {
        let mut conn = open_in_memory();
        let ids: Vec<i64> = ["one", "two", "three"]
            .iter()
            .enumerate()
            .map(|(n, handle)| {
                let lib = library(&mut conn, handle);
                reserve_blob(
                    &mut conn,
                    lib.library,
                    &PublicationId::new([n as u8; 16]),
                    BlobPath::Part(0),
                    1,
                    &QuotaRules::default(),
                    0,
                    1000,
                )
                .unwrap();
                lib.library
            })
            .collect();
        let later = 1000 + 30 * DAY;
        assert_eq!(expire(&conn, 30, later, 2).unwrap().len(), 2);
        assert_eq!(expire(&conn, 30, later, 2).unwrap().len(), 1);
        assert!(expire(&conn, 30, later, 2).unwrap().is_empty());
        let first = expire_libraries(&mut conn, 30, later, 2).unwrap();
        let second = expire_libraries(&mut conn, 30, later, 2).unwrap();
        assert_eq!([first.libraries, second.libraries].concat(), ids);
        assert!(
            libraries(&conn, &LibrariesConfig::default())
                .unwrap()
                .is_empty()
        );
    }
}
