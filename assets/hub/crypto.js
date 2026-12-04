// The hub reader's cryptography: publication and catalog blobs, sync records, personal
// records and key slots, with WebCrypto and DecompressionStream. The layouts are those
// of the instance (Rust): src/publication/seal.rs, crates/shelfgauge-core/src/
// publication/, crates/shelfgauge-core/src/catalog/, crates/shelfgauge-core/src/keys.rs
// and src/hub_client/catalog.rs; tests/fixtures/publication/ and tests/fixtures/catalog/
// hold the shared vectors (personal.json for the personal records and the slots).

// The publication format and record versions this reader opens. Format 2 (0.21) has a
// plaintext header in each blob: the manifest's holds the book key sealed under the
// publishing library's key (see KeyHeader in crates/shelfgauge-core).
export const FORMAT_VERSION = 2;
export const RECORD_VERSION = 1;
// Personal records (V3 Phase 42): kind "p" on the hub, sealed under a generation of
// the person's personal key.
export const PERSONAL_VERSION = 2;
export const PERSONAL_KIND = "p";
// Key slots (a bundle, a pairing payload): their version and slot kinds.
const SLOTS_VERSION = 2;
export const ACCOUNT_SLOT = 1;
export const PERSONAL_SLOT = 2;
const MAX_SLOTS = 64;
// The key scope this reader knows; another one needs a newer shelfgauge.
export const LIBRARY_SCOPE = "library";
// The key scope of a library's catalog for people of other libraries (V3 Phase 51):
// its catalog key is sealed under the audience key, as a record of its own kind.
export const AUDIENCE_SCOPE = "audience";
const KEY_KINDS = { [LIBRARY_SCOPE]: "catalog_key", [AUDIENCE_SCOPE]: "audience_catalog_key" };
// The catalog format version this reader opens (a library's Showcase; its own
// versions, the same envelope).
export const CATALOG_FORMAT_VERSION = 3;
// The largest plaintexts of a catalog's index and chunks (as the core's limits).
export const MAX_INDEX_LEN = 2 * 1024 * 1024;
export const MAX_CHUNK_LEN = 16 * 1024 * 1024;
// The largest blob header.
const MAX_HEADER_LEN = 4096;

const NONCE_LEN = 12;
const TAG_LEN = 16;
// A blob that inflates to more than this is refused (a hub blob is at most 64 MiB
// before inflating; this bounds a deflate bomb).
const INFLATE_LIMIT = 256 * 1024 * 1024;

const encoder = new TextEncoder();

/** Bytes as lowercase hex. */
export function hex(bytes) {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

/** Hex to bytes; throws on anything else. */
export function unhex(text) {
  if (text.length % 2 || /[^0-9a-f]/i.test(text)) {
    throw new Error("not hex");
  }
  const out = new Uint8Array(text.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(text.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

/** Bytes as base64url without padding (the records' binary values). */
export function base64url(bytes) {
  let s = "";
  for (const b of bytes) {
    s += String.fromCharCode(b);
  }
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** base64url (with or without padding) to bytes; throws on anything else. */
export function unbase64url(text) {
  if (/[^A-Za-z0-9_-]/.test(text.replace(/=+$/, ""))) {
    throw new Error("not base64url");
  }
  const s = atob(text.replace(/-/g, "+").replace(/_/g, "/").replace(/=+$/, ""));
  return Uint8Array.from(s, (c) => c.charCodeAt(0));
}

function concat(...parts) {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

function u16(n) {
  return new Uint8Array([n >> 8, n & 0xff]);
}

function u32(n) {
  return new Uint8Array([(n >>> 24) & 0xff, (n >>> 16) & 0xff, (n >>> 8) & 0xff, n & 0xff]);
}

function readU32(bytes, at) {
  return new DataView(bytes.buffer, bytes.byteOffset + at, 4).getUint32(0);
}

/** An AES-256-GCM key from 32 raw bytes (not extractable). */
export function aesKey(raw) {
  return crypto.subtle.importKey("raw", raw, "AES-GCM", false, ["encrypt", "decrypt"]);
}

/** The HMAC-SHA256 key of an account key (for record ids). */
export function macKey(raw) {
  return crypto.subtle.importKey("raw", raw, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
}

/**
 * The associated data of a publication blob: version, publication id, path, a zero
 * byte, the plaintext header.
 */
export function blobAssociatedData(version, publicationId, path, header = new Uint8Array(0)) {
  return concat(u16(version), publicationId, encoder.encode(path), new Uint8Array([0]), header);
}

/**
 * A sealed blob taken apart: `{ version, header, nonce, ciphertext }`; throws for an
 * unknown version (with a message for the person) and a malformed blob.
 */
export function envelope(data) {
  return parseEnvelope(data, FORMAT_VERSION, "");
}

/** A sealed catalog blob taken apart, as `envelope` with the catalog's version. */
export function catalogEnvelope(data) {
  return parseEnvelope(data, CATALOG_FORMAT_VERSION, "catalog ");
}

function parseEnvelope(data, expected, what) {
  if (data.length < 4) {
    throw new Error("truncated");
  }
  const version = (data[0] << 8) | data[1];
  if (version !== expected) {
    throw new Error(`unsupported ${what}version ${version}; ${version < expected ? "made by an older shelfgauge" : "a newer shelfgauge may be needed"}`);
  }
  const headerLen = (data[2] << 8) | data[3];
  if (headerLen > MAX_HEADER_LEN || data.length < 4 + headerLen + NONCE_LEN + TAG_LEN) {
    throw new Error("truncated");
  }
  return {
    version,
    header: data.subarray(4, 4 + headerLen),
    nonce: data.subarray(4 + headerLen, 4 + headerLen + NONCE_LEN),
    ciphertext: data.subarray(4 + headerLen + NONCE_LEN),
  };
}

/**
 * The key header of a manifest blob (not yet authenticated: the manifest's tag checks
 * it when it is opened): `{ library, key_scope, key_owner, key_id, book_key }`.
 */
export function keyHeader(manifest) {
  const header = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(envelope(manifest).header));
  if (typeof header.library !== "string" || typeof header.key_scope !== "string"
    || typeof header.key_owner !== "string" || !Number.isInteger(header.key_id)
    || typeof header.book_key !== "string") {
    throw new Error("a bad manifest header");
  }
  return header;
}

/**
 * The book key (an AES key) of publication `idHex` from its key header with the
 * library key generation (an AES key) the header names.
 */
export async function bookKeyFromHeader(header, libraryKey, idHex) {
  const raw = await openRecord(libraryKey, "book_key", idHex, unbase64url(header.book_key));
  return aesKey(raw);
}

/**
 * The associated data of a catalog blob: "sg-catalog", 0, version, library id (16
 * bytes), path ("index", "c/<n>", "t/<cover id>"), 0, the plaintext header.
 */
export function catalogAssociatedData(version, libraryId, path, header = new Uint8Array(0)) {
  return concat(encoder.encode("sg-catalog"), new Uint8Array([0]), u16(version), libraryId,
    encoder.encode(path), new Uint8Array([0]), header);
}

/**
 * The header of a catalog's index blob (authenticated only once the index opens):
 * `{ library, key_scope, key_owner, key_id, catalog_key }`.
 */
export function catalogHeader(index) {
  const header = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(catalogEnvelope(index).header));
  if (typeof header.library !== "string" || typeof header.key_scope !== "string"
    || typeof header.key_owner !== "string" || !Number.isInteger(header.key_id)
    || typeof header.catalog_key !== "string") {
    throw new Error("a bad catalog header");
  }
  return header;
}

/**
 * The catalog key (an AES key) from an index header, with the key generation (an AES
 * key) the header names: the library key for the members' catalog (a record of kind
 * "catalog_key"), the audience key for the audience's ("audience_catalog_key"); id the
 * library id. A scope this reader does not know throws.
 */
export async function catalogKeyFromHeader(header, key) {
  const kind = KEY_KINDS[header.key_scope];
  if (!kind) {
    throw new Error("a catalog of a newer shelfgauge");
  }
  const raw = await openRecord(key, kind, header.library, unbase64url(header.catalog_key));
  return aesKey(raw);
}

/**
 * Opens catalog blob `path` of library `libraryId` (16 bytes) with the catalog key:
 * decrypt (the header authenticated), unpad, inflate up to `limit` bytes.
 */
export async function openCatalogBlob(catalogKey, libraryId, path, blob, limit) {
  const e = catalogEnvelope(blob);
  const plain = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: e.nonce, additionalData: catalogAssociatedData(e.version, libraryId, path, e.header) },
    catalogKey,
    e.ciphertext,
  );
  return inflate(unpad(new Uint8Array(plain)), limit);
}

/** The associated data of a record: "sg-record", version, kind, 0, id. */
export function recordAssociatedData(version, kind, id) {
  return concat(encoder.encode("sg-record"), u16(version), encoder.encode(kind), new Uint8Array([0]), encoder.encode(id));
}

async function decrypt(key, data, ad, versions) {
  if (data.length < 2 + NONCE_LEN + TAG_LEN) {
    throw new Error("truncated");
  }
  const version = (data[0] << 8) | data[1];
  if (!versions.includes(version)) {
    throw new Error(`unsupported version ${version}; a newer shelfgauge may be needed`);
  }
  const plain = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: data.subarray(2, 2 + NONCE_LEN), additionalData: ad(version) },
    key,
    data.subarray(2 + NONCE_LEN),
  );
  return new Uint8Array(plain);
}

async function encrypt(key, version, ad, plain, nonce) {
  const iv = nonce || crypto.getRandomValues(new Uint8Array(NONCE_LEN));
  const ciphertext = await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: ad }, key, plain);
  return concat(u16(version), iv, new Uint8Array(ciphertext));
}

/**
 * The padded size for `len` bytes (the length field included): the smallest of
 * 256, 288, 324, ... (each the previous plus an eighth, rounded down) that holds them.
 */
export function bucket(len) {
  let size = 256;
  while (size < len) {
    size += Math.floor(size / 8);
  }
  return size;
}

/** `data` padded to its bucket: `[len u32 BE][data][zeros]`. */
export function pad(data) {
  const out = new Uint8Array(bucket(4 + data.length));
  out.set(u32(data.length), 0);
  out.set(data, 4);
  return out;
}

/** The content of a padded plaintext: `[len u32 BE][data][zeros]`. */
export function unpad(padded) {
  if (padded.length < 4) {
    throw new Error("truncated");
  }
  const len = new DataView(padded.buffer, padded.byteOffset, 4).getUint32(0);
  if (len > padded.length - 4) {
    throw new Error("truncated");
  }
  return padded.subarray(4, 4 + len);
}

/** Inflates raw deflate (RFC 1951), refusing more than `limit` bytes. */
export async function inflate(data, limit = INFLATE_LIMIT) {
  const stream = new Blob([data]).stream().pipeThrough(new DecompressionStream("deflate-raw"));
  const reader = stream.getReader();
  const chunks = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) {
      break;
    }
    size += value.length;
    if (size > limit) {
      await reader.cancel();
      throw new Error("too large");
    }
    chunks.push(value);
  }
  return concat(...chunks);
}

/**
 * Opens blob `path` ("manifest", "p/<n>", "i/<n>") of publication `publicationId`
 * (16 bytes) with its book key (an AES key): decrypt (the header authenticated),
 * unpad, inflate.
 */
export async function openBlob(bookKey, publicationId, path, blob) {
  const e = envelope(blob);
  const plain = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: e.nonce, additionalData: blobAssociatedData(e.version, publicationId, path, e.header) },
    bookKey,
    e.ciphertext,
  );
  return inflate(unpad(new Uint8Array(plain)));
}

/** Opens an invite's payload with its one-time key (an AES key): the parsed JSON. */
export async function openInvite(oneTimeKey, sealed) {
  return JSON.parse(new TextDecoder().decode(await openRecord(oneTimeKey, "invite", "", sealed)));
}

/**
 * Key slots as bytes: `[2][count]`, then per slot `[kind][key_id u32 BE][key 32]`.
 * `slots` is `[{ kind, key_id, key }]` (key 32 raw bytes), the account key first.
 */
export function encodeSlots(slots) {
  const out = new Uint8Array(2 + slots.length * 37);
  out[0] = SLOTS_VERSION;
  out[1] = slots.length;
  slots.forEach((s, i) => {
    out[2 + i * 37] = s.kind;
    out.set(u32(s.key_id), 3 + i * 37);
    out.set(s.key, 7 + i * 37);
  });
  return out;
}

/**
 * Key slots from bytes, checked as the core does: the version, exactly the length,
 * one account key with key_id 0, no slot twice, personal generations from 1. Slots
 * of kinds a newer shelfgauge added are kept as they are.
 */
export function decodeSlots(bytes) {
  if (bytes.length < 2) {
    throw new Error("truncated");
  }
  if (bytes[0] !== SLOTS_VERSION) {
    throw new Error(`unsupported key slots version ${bytes[0]}; ${bytes[0] < SLOTS_VERSION ? "made by an older shelfgauge" : "a newer shelfgauge may be needed"}`);
  }
  const count = bytes[1];
  if (count > MAX_SLOTS || bytes.length !== 2 + count * 37) {
    throw new Error("malformed key slots");
  }
  const slots = [];
  for (let i = 0; i < count; i++) {
    const at = 2 + i * 37;
    const slot = { kind: bytes[at], key_id: readU32(bytes, at + 1), key: bytes.slice(at + 5, at + 37) };
    const badId = (slot.kind === ACCOUNT_SLOT && slot.key_id !== 0) || (slot.kind === PERSONAL_SLOT && slot.key_id === 0);
    if (badId || slots.some((s) => s.kind === slot.kind && s.key_id === slot.key_id)) {
      throw new Error("malformed key slots");
    }
    slots.push(slot);
  }
  if (slots.filter((s) => s.kind === ACCOUNT_SLOT).length !== 1) {
    throw new Error("malformed key slots");
  }
  return slots.filter((s) => s.kind === ACCOUNT_SLOT).concat(slots.filter((s) => s.kind !== ACCOUNT_SLOT));
}

/**
 * Seals key slots (bytes of `encodeSlots`) as a record of `kind` ("bundle" under a
 * password's wrapping key, "pairing" under a pairing link's one-time key), empty id.
 */
export function sealSlots(key, kind, bytes, nonce) {
  return sealRecord(key, kind, "", bytes, nonce);
}

/** Opens key slots sealed by `sealSlots`: the slot list. */
export async function openSlots(key, kind, sealed) {
  return decodeSlots(await openRecord(key, kind, "", sealed));
}

/** Opens record `id` of `kind` with the account key (an AES key). */
export function openRecord(accountKey, kind, id, data) {
  return decrypt(accountKey, data, (version) => recordAssociatedData(version, kind, id), [RECORD_VERSION]);
}

/**
 * Seals the plaintext bytes of record `id` of `kind`. `nonce` only for fixed test
 * vectors: a nonce must never be used twice with one key.
 */
export function sealRecord(accountKey, kind, id, plain, nonce) {
  return encrypt(accountKey, RECORD_VERSION, recordAssociatedData(RECORD_VERSION, kind, id), plain, nonce);
}

/** Seals a device name (kind "device", empty id). */
export function sealDeviceName(accountKey, name) {
  return sealRecord(accountKey, "device", "", encoder.encode(name));
}

/** Opens a device name sealed by `sealDeviceName`. */
export async function openDeviceName(accountKey, sealed) {
  return new TextDecoder("utf-8", { fatal: true }).decode(await openRecord(accountKey, "device", "", sealed));
}

async function mac(key, label, contentKey) {
  const sig = await crypto.subtle.sign("HMAC", key, concat(encoder.encode(label), contentKey));
  return base64url(new Uint8Array(sig));
}

/**
 * The record id of a book this library delivered (its `delivery` and a device's
 * `shelf_release`): HMAC(account key, "shelf" ‖ content key).
 */
export function shelfId(macKey, contentKey) {
  return mac(macKey, "shelf", contentKey);
}

/**
 * The inner id of a book's personal position and shelf entry: its content key in
 * base64url (one record of each per book).
 */
export function contentId(contentKey) {
  return base64url(contentKey);
}

/**
 * The hub id of the personal record with `kind` and inner `id`: HMAC(personal key,
 * "p" ‖ kind ‖ 0 ‖ id). `macKey` is the generation's HMAC key.
 */
export function personalId(macKey, kind, id) {
  return mac(macKey, "p", concat(encoder.encode(kind), new Uint8Array([0]), encoder.encode(id)));
}

/** The associated data of personal record `hubId` under generation `keyId`. */
export function personalAssociatedData(hubId, keyId) {
  return concat(recordAssociatedData(PERSONAL_VERSION, PERSONAL_KIND, hubId), new Uint8Array([0]), u32(keyId));
}

/** The generation a personal record is sealed under (its header; no key needed). */
export function personalKeyId(data) {
  if (data.length < 2) {
    throw new Error("truncated");
  }
  const version = (data[0] << 8) | data[1];
  if (version !== PERSONAL_VERSION) {
    throw new Error(`unsupported version ${version}`);
  }
  if (data.length < 6 + NONCE_LEN + TAG_LEN) {
    throw new Error("truncated");
  }
  return readU32(data, 2);
}

/**
 * Seals a personal record (plaintext bytes `plain` of `kind` with inner `id`) under
 * generation `keyId` (its AES key `aesKey`) as hub record `hubId` (`personalId`).
 * `nonce` only for fixed test vectors.
 */
export async function sealPersonal(aesKey, keyId, hubId, kind, id, plain, nonce) {
  const iv = nonce || crypto.getRandomValues(new Uint8Array(NONCE_LEN));
  const inner = pad(concat(encoder.encode(kind), new Uint8Array([0]), encoder.encode(id), new Uint8Array([0]), plain));
  const ciphertext = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv, additionalData: personalAssociatedData(hubId, keyId) },
    aesKey,
    inner,
  );
  return concat(u16(PERSONAL_VERSION), u32(keyId), iv, new Uint8Array(ciphertext));
}

/**
 * Opens personal record `hubId` with its generation's AES and HMAC keys:
 * `{ kind, id, plain }`, the inner kind and id checked against `hubId`.
 */
export async function openPersonal(aesKey, macKeyOf, hubId, data) {
  const keyId = personalKeyId(data);
  const padded = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: data.subarray(6, 6 + NONCE_LEN), additionalData: personalAssociatedData(hubId, keyId) },
    aesKey,
    data.subarray(6 + NONCE_LEN),
  );
  const inner = unpad(new Uint8Array(padded));
  const first = inner.indexOf(0);
  const second = first < 0 ? -1 : inner.indexOf(0, first + 1);
  if (first < 1 || second < first + 2) {
    throw new Error("malformed personal record");
  }
  const strict = new TextDecoder("utf-8", { fatal: true });
  const kind = strict.decode(inner.subarray(0, first));
  const id = strict.decode(inner.subarray(first + 1, second));
  if ((await personalId(macKeyOf, kind, id)) !== hubId) {
    throw new Error("malformed personal record");
  }
  return { kind, id, plain: inner.slice(second + 1) };
}
