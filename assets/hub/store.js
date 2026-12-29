// The hub reader's state in this browser and its calls to the hub.
//
// A browser holds the accounts of one person, of one library or several (Phase 30);
// one of them is active (V3 Phase 53.3). The registry database "shelfgauge-reader" has
// - "accounts": { account, library, library_name, handle, name, role, device, token,
//   aes, mac, personal: { key_id, aes, mac } | null, older: [{ key_id, aes, mac }],
//   ring: { iv, sealed }, keys:
//   { <key_id>: AES CryptoKey }, devices_seen, password_seen, device_label, added_at,
//   used_at }
//   — device_label this device's name from the last device list (opened; "" without
//   one, absent before the first list); aes and mac
//   are non-extractable CryptoKeys of the account key, personal those of the newest
//   generation of the personal key (V3 Phase 42; null on a device signed in after a
//   reset), older the other generations this device holds (V3 Phase 43: their
//   records are read and moved to the newest), ring the account's key slots (crypto.js encodeSlots)
//   sealed under this browser's device key, opened only to reseal them (a new
//   password, Add a device); keys the library key generations; used_at when it was
//   last active (ms; absent before V3 Phase 53.3);
// - "app": "current" → the active account, "device_key" → this browser's device key
//   (a non-extractable AES-GCM CryptoKey: the raw keys never rest here in clear).
// Each account has its own database "shelfgauge-account-<account>":
// - "state": "seq" → the cursor of the last pull, "synced_at" → when a pull last
//   reached the hub's newest record (ms), "password_changed" → the last password change
//   the hub told, "offline:<publication>" → every blob of it is cached ({ content_key },
//   or true from an older reader: the content key keeps a copy whose shelf item moved to
//   a new publication, Phase 31.6);
// - "records": the account's sync records, still encrypted: { kind, id, seq, data }
//   (data a Uint8Array, null for a deleted record; a deletion made here also has
//   deleted_at, Unix seconds); changes made here are written here first. A personal
//   record (kind "p" on the hub) is kept under its inner kind and id (annotation,
//   position, shelf_item) with hub_kind "p" and hub_id (indexed: a deletion arrives
//   with the hub id only); one of a generation this device lacks stays under ["p",
//   hub id]; "seq" is the hub's version it is, or was made from when changed here
//   (null: not known; what waits for a push is in "outbox", not told by "seq");
// - "outbox": { kind, id } of the records changed here and not pushed yet;
// - "copies": books opened from book files (bookfile.js): { publication,
//   content_key, title, authors, key_id, imported_at }; "files": their sealed blobs
//   { publication, path, blob }.
// The cache "shelfgauge-reads" holds, per account, the other hubs its pages may read from
// (`refreshReads`; the Service Worker puts them into the pages' `connect-src`).
// Plaintext is never stored, only the kinds and ids of personal records: records are
// opened when a page needs them.
//
// Merging follows the instance (src/hub_client/merge.rs): per record the newer
// `updated_at` wins, on equal times the bytewise larger plaintext; a record changed
// here that loses is replaced and leaves the outbox. The hub refuses a push of the
// person's own records based on an older version than it holds: pulled, merged and
// pushed again (`push`). Record plaintexts are written
// exactly as the instance writes them (keys sorted, compact JSON; pinned by
// tests/fixtures/publication/record_plaintexts.json), since ties compare bytes.
import * as c from "./crypto.js";

const REGISTRY = "shelfgauge-reader";
const REGISTRY_VERSION = 1;
const ACCOUNT_VERSION = 3;
// The record kinds sealed under the personal key (inside hub kind "p").
// What other libraries write into the account through a reply token (V3 Phase 50),
// sealed to a request's one-time key or under a grant key, opaque to the hub and to
// the home library.
export const INBOX_KIND = "inbox";

// Letters to this person (V3 Phase 53): sealed to their mail key by the sender, with
// the hub's stamp (who sent it, when, with which key); taken into `letter` records by
// mail.js.
export const MAIL_KIND = "mail";

export const PERSONAL_KINDS = ["access", "annotation", "contact", "group", "letter", "pin", "position", "shelf_item", "star"];
// The hub protocol this reader speaks (`protocol` in `GET /api/info`; V3 is 3).
export const PROTOCOL = 3;
// The most records in one push, and the largest record the hub takes.
const PUSH_BATCH = 500;
const MAX_RECORD_BYTES = 1024 * 1024;

/** The hub's base path ("" at the root), from the page. */
export const base = document.body.dataset.base || "";

const databases = new Map();

function openDb(name, version, upgrade) {
  if (!databases.has(name)) {
    databases.set(name, new Promise((resolve, reject) => {
      const open = indexedDB.open(name, version);
      open.onupgradeneeded = (event) => upgrade(open.result, event.oldVersion, open.transaction);
      open.onsuccess = () => {
        const d = open.result;
        // A newer version of the app (another tab) upgrades the database: this tab
        // lets go and reloads into the new version.
        d.onversionchange = () => {
          d.close();
          location.reload();
        };
        resolve(d);
      };
      open.onerror = () => reject(open.error);
      // An older tab holds the database open and did not let go.
      open.onblocked = () => reject(new Error("Close the other shelfgauge tabs and reload this page."));
    }));
  }
  return databases.get(name);
}

function registry() {
  return openDb(REGISTRY, REGISTRY_VERSION, (d, old) => {
    if (old < 1) {
      d.createObjectStore("accounts", { keyPath: "account" });
      d.createObjectStore("app");
    }
  });
}

function accountDbName(account) {
  return `shelfgauge-account-${account}`;
}

function accountDb(account) {
  return openDb(accountDbName(account), ACCOUNT_VERSION, (d, old, upgrading) => {
    if (old < 1) {
      d.createObjectStore("state");
      d.createObjectStore("records", { keyPath: ["kind", "id"] });
      d.createObjectStore("outbox", { keyPath: ["kind", "id"] });
      d.createObjectStore("copies", { keyPath: "publication" });
      d.createObjectStore("files", { keyPath: ["publication", "path"] });
    }
    if (old < 2) {
      // The library's catalog (showcase.js): "index", "c/<n>" and "t/<cover id>".
      d.createObjectStore("catalog");
    }
    if (old < 3) {
      // V3 Phase 42: the personal records. The records of 0.25 are gone on the hub:
      // pulled again from the start.
      d.deleteObjectStore("records");
      d.deleteObjectStore("outbox");
      d.createObjectStore("records", { keyPath: ["kind", "id"] }).createIndex("hub", "hub_id");
      d.createObjectStore("outbox", { keyPath: ["kind", "id"] });
      if (old >= 1) {
        upgrading.objectStore("state").delete("seq");
        upgrading.objectStore("state").delete("synced_at");
      }
    }
  });
}

function done(request) {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

async function run(database, stores, mode, fn) {
  const t = (await database).transaction(stores, mode);
  const finished = new Promise((resolve, reject) => {
    t.oncomplete = resolve;
    t.onerror = () => reject(t.error);
    t.onabort = () => reject(t.error || new Error("aborted"));
  });
  const result = await fn(t);
  await finished;
  return result;
}

/** A transaction on the database of account `p`. */
function tx(p, stores, mode, fn) {
  return run(accountDb(p.account), stores, mode, fn);
}

/** A transaction on the registry. */
function reg(stores, mode, fn) {
  return run(registry(), stores, mode, fn);
}

// ---------- The accounts of this browser ----------

// An account of a reader before V3 Phase 42 has no key ring: it is not shown (its
// keys and records belong to a hub that no longer has them), and signing in again
// replaces it.
function current_format(a) {
  return Boolean(a && a.ring);
}

/** Every account held here, oldest first. */
export async function accounts() {
  const all = await reg(["accounts"], "readonly", (t) => done(t.objectStore("accounts").getAll()));
  return all.filter(current_format).sort((a, b) => a.added_at - b.added_at);
}

/** The account with this public id, or null. */
export async function account(id) {
  const a = await reg(["accounts"], "readonly", (t) => done(t.objectStore("accounts").get(id)));
  return current_format(a) ? a : null;
}

/** This browser's device key (made the first time): it seals the accounts' key rings. */
async function deviceKey() {
  const kept = await reg(["app"], "readonly", (t) => done(t.objectStore("app").get("device_key")));
  if (kept) {
    return kept;
  }
  const key = await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false, ["encrypt", "decrypt"]);
  // Another tab may have made one meanwhile: the first stays.
  return reg(["app"], "readwrite", async (t) => {
    const app = t.objectStore("app");
    const again = await done(app.get("device_key"));
    if (again) {
      return again;
    }
    app.put(key, "device_key");
    return key;
  });
}

const RING_AD = new TextEncoder().encode("sg-ring");

/** Key slots (bytes) sealed under the device key: `{ iv, sealed }`. */
async function sealRing(slots) {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const sealed = await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: RING_AD }, await deviceKey(), slots);
  return { iv, sealed: new Uint8Array(sealed) };
}

/**
 * The key slots of account `p` as this device holds them (`[{ kind, key_id, key }]`,
 * raw keys: zero them after use). Only to reseal them: a new password, Add a device.
 */
export async function ringSlots(p) {
  const plain = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: p.ring.iv, additionalData: RING_AD },
    await deviceKey(),
    p.ring.sealed,
  );
  return c.decodeSlots(new Uint8Array(plain));
}

/** Whether this device holds account `p`'s personal key. */
export function hasPersonal(p) {
  return Boolean(p.personal);
}

/** The keys of generation `keyId` of account `p`'s personal key held here, or null. */
function generation(p, keyId) {
  if (p.personal && p.personal.key_id === keyId) {
    return p.personal;
  }
  return (p.older || []).find((g) => g.key_id === keyId) || null;
}

/** The generations of the personal key this device holds, newest first. */
export function generations(p) {
  return [p.personal, ...(p.older || [])].filter(Boolean).map((g) => g.key_id);
}

/**
 * The personal keys of `slots` as account `p` keeps them: the newest as `personal`,
 * the others as `older` (non-extractable CryptoKeys).
 */
async function personalKeys(slots) {
  const held = slots.filter((s) => s.kind === c.PERSONAL_SLOT).sort((a, b) => b.key_id - a.key_id);
  const keys = [];
  for (const s of held) {
    keys.push({ key_id: s.key_id, aes: await c.aesKey(s.key), mac: await c.macKey(s.key) });
  }
  return { personal: keys[0] || null, older: keys.slice(1) };
}

/**
 * Takes the personal key generations of `slots` (raw keys, zeroed here) into account
 * `p` beside the ones it holds (a bundle opened with the password, a recovery copy, a
 * new generation made here); the account key stays. The account as stored now.
 */
export async function adoptSlots(p, slots) {
  const ring = await ringSlots(p);
  for (const s of slots) {
    if (s.kind === c.PERSONAL_SLOT && !ring.some((r) => r.kind === s.kind && r.key_id === s.key_id)) {
      ring.push({ kind: s.kind, key_id: s.key_id, key: s.key.slice() });
    }
    s.key.fill(0);
  }
  const { personal, older } = await personalKeys(ring);
  const sealed = await sealRing(c.encodeSlots(ring));
  ring.forEach((s) => s.key.fill(0));
  p = await updateAccount(p, { personal, older, ring: sealed });
  await reopenKept(p);
  return p;
}

/**
 * Opens the personal records of account `p` kept as the hub has them (pulled while
 * this device lacked their generation) with the keys it holds now: each takes its
 * place under its inner kind and id unless a newer one is there (then it stays kept,
 * for **Forget old data**). Nothing is pushed: they are on the hub already.
 */
async function reopenKept(p) {
  const kept = await tx(p, ["records"], "readonly", (t) =>
    done(t.objectStore("records").getAll(IDBKeyRange.bound([c.PERSONAL_KIND, ""], [c.PERSONAL_KIND, "￿"]))));
  for (const r of kept) {
    if (!r.data) {
      continue;
    }
    const local = await localOf(p, { kind: c.PERSONAL_KIND, id: r.hub_id || r.id, seq: r.seq, data: r.data }, undefined);
    if (local.kind === c.PERSONAL_KIND) {
      continue; // Still a generation this device lacks.
    }
    const here = await tx(p, ["records"], "readonly", (t) => done(t.objectStore("records").get([local.kind, local.id])));
    if (!(await remoteWins(p, local, here))) {
      continue;
    }
    await tx(p, ["records"], "readwrite", (t) => {
      t.objectStore("records").put(local);
      t.objectStore("records").delete([r.kind, r.id]);
    });
  }
}

/** Thrown when a mark is made on a device that does not hold the personal key. */
export class NoPersonalKey extends Error {}

/** When account `a` was last active here (ms), or came here. */
export function usedAt(a) {
  return a.used_at || a.added_at || 0;
}

/** The last used of `all`, or null. */
function lastUsed(all) {
  return all.reduce((best, a) => (!best || usedAt(a) > usedAt(best) ? a : best), null);
}

/** The active account of this browser (the last chosen, else the last used), or null. */
async function active() {
  const all = await accounts();
  const chosen = await reg(["app"], "readonly", (t) => done(t.objectStore("app").get("current")));
  return all.find((a) => a.account === chosen) || lastUsed(all);
}

// The account this page was opened with (V3 Phase 53.3): another tab may make another
// one active, and what is done here still goes to this one.
let pageAccount = null;
// Whether another account is active by now (`onAccountChange`).
let replacedHere = false;

/**
 * The account of this page: the active one when the page first asked, whatever other
 * tabs switch to since; null without one.
 */
export async function current() {
  const p = (pageAccount && await account(pageAccount)) || await active();
  pageAccount = p ? p.account : null;
  return p;
}

/** Whether another tab switched accounts since this page was opened. */
export function replaced() {
  return replacedHere;
}

// Tells the other tabs that the active account may have changed.
const changes = "BroadcastChannel" in self ? new BroadcastChannel("shelfgauge-account") : null;

function announce() {
  if (changes) {
    changes.postMessage("changed");
  }
}

/**
 * Calls `fn(active, replaced, restored)` when another tab may have switched accounts:
 * `active` the account active now (or null), `replaced` whether it is not this page's,
 * `restored` for a page the browser kept and shows again (Back). A hidden page looks
 * when it is shown: a phone freezes it, and a read begun then stays open and holds up
 * every other page of the reader.
 */
export function onAccountChange(fn) {
  const look = async (restored) => {
    const now = await active();
    replacedHere = (now ? now.account : null) !== pageAccount;
    fn(now, replacedHere, restored);
  };
  let missed = false;
  const told = () => {
    missed = document.visibilityState === "hidden";
    if (!missed) {
      look(false).catch((e) => console.error(e));
    }
  };
  if (changes) {
    changes.addEventListener("message", told);
  }
  document.addEventListener("visibilitychange", () => missed && told());
  addEventListener("pageshow", (event) => event.persisted && look(true).catch((e) => console.error(e)));
}

/** Makes account `id` active in the open registry transaction `t`. */
async function activate(t, id) {
  const all = t.objectStore("accounts");
  const app = t.objectStore("app");
  const before = await done(app.get("current"));
  const at = Date.now();
  // The one left was in use until now, the new one is the last used.
  for (const [key, time] of [[before, at], [id, at + 1]]) {
    const a = key && await done(all.get(key));
    if (a) {
      all.put(Object.assign({}, a, { used_at: time }));
    }
  }
  app.put(id, "current");
}

/**
 * Makes account `id` the active one. This page keeps its own account until it is left,
 * so that it loads anew if the browser keeps it and shows it again (Back).
 */
export async function setCurrent(id) {
  await reg(["accounts", "app"], "readwrite", (t) => activate(t, id));
  replacedHere = id !== pageAccount;
  announce();
}

/** Stores account `p` (new or signed in again) and makes it the active one. */
export async function saveAccount(p) {
  await reg(["accounts", "app"], "readwrite", (t) => {
    t.objectStore("accounts").put(p);
    return activate(t, p.account);
  });
  pageAccount = p.account;
  replacedHere = false;
  announce();
  return p;
}

/** Changes fields of account `p` in the registry; the account as stored now. */
export async function updateAccount(p, fields) {
  const now = Object.assign({}, (await account(p.account)) || p, fields);
  await reg(["accounts"], "readwrite", (t) => t.objectStore("accounts").put(now));
  return now;
}

/** The publications account `p` has here: its shelf, copies and books kept whole. */
async function publicationsOf(p) {
  const ids = new Set();
  for (const item of await shelf(p)) {
    ids.add(item.publication);
  }
  for (const copy of await copies(p)) {
    ids.add(copy.publication);
  }
  // Earlier publications of shelf books kept here (hub.js `keptCopy`).
  for (const id of (await offlineMarks(p)).keys()) {
    ids.add(id);
  }
  return ids;
}

/**
 * Forgets account `p` here: its records, outbox, book file copies, downloaded
 * publications (but those another account here has too) and keys. Other accounts stay;
 * if `p` was the active one, the last used of them becomes active.
 */
export async function forget(p) {
  let publications = new Set();
  try {
    publications = await publicationsOf(p);
    for (const a of await accounts()) {
      if (a.account !== p.account) {
        (await publicationsOf(a)).forEach((id) => publications.delete(id));
      }
    }
  } catch (e) {
    // A database is broken or gone: no download is dropped that may be another
    // account's (hub.js `dropUnshelved` drops what is on no shelf).
    publications = new Set();
  }
  await dropBlobs((id) => publications.has(id));
  if ("caches" in self) {
    await (await caches.open(READS)).delete(readsKey(p)).catch(() => {});
  }
  await reg(["accounts", "app"], "readwrite", async (t) => {
    const app = t.objectStore("app");
    t.objectStore("accounts").delete(p.account);
    if ((await done(app.get("current"))) === p.account) {
      const next = lastUsed((await done(t.objectStore("accounts").getAll())).filter(current_format));
      if (next) {
        app.put(next.account, "current");
      } else {
        app.delete("current");
      }
    }
  });
  if (pageAccount === p.account) {
    pageAccount = null;
  }
  announce();
  const name = accountDbName(p.account);
  const opened = databases.get(name);
  databases.delete(name);
  if (opened) {
    (await opened).close();
  }
  await done(indexedDB.deleteDatabase(name));
}

/** Thrown when the hub no longer accepts an account's token (signed out, removed). */
export class Unpaired extends Error {}

/**
 * The hub's operator suspended the library or the account: nothing is sent, the
 * changes stay in the outbox, reading goes on.
 */
export class Suspended extends Error {}

/** Thrown when the hub is out of reach behind its proxy (a 5xx answer). */
export class Unreachable extends Error {}

/**
 * Thrown when the hub sheds load (`503 busy`, Phase A): as quiet as the hub being out
 * of reach, tried again later; `retryAfter` is the hub's `Retry-After` in seconds.
 */
export class Busy extends Unreachable {
  constructor(message, retryAfter) {
    super(message);
    this.retryAfter = retryAfter;
  }
}

/** Thrown when the hub is full (`507 hub_full`): changes wait here. */
export class HubFull extends Error {}

/**
 * A call to the hub's API, with a token if given. The hub answers its API with JSON
 * or ciphertext, never HTML: an HTML page is from something in between (ngrok's
 * warning page, a Wi-Fi sign-in page) and counts as the hub being out of reach.
 */
export async function api(path, options = {}, token) {
  // ngrok's free plan answers browser requests without its cookie with a warning
  // page; this header lets them through (other proxies ignore it).
  const headers = Object.assign({ "ngrok-skip-browser-warning": "1" }, options.headers);
  if (token) {
    headers.Authorization = `Bearer ${token}`;
  }
  // Debug builds: what a phone waits for (the route alone, never a body or an id).
  const call = `${options.method || "GET"} ${path.split("?")[0].replace(/[0-9a-f]{32}|\d+/g, "…")}`;
  self.sgLog?.("api", call);
  const response = await fetch(`${base}/api/${path}`, Object.assign({}, options, { headers, cache: "no-store" }));
  self.sgLog?.("api", call, response.status);
  if ((response.headers.get("Content-Type") || "").startsWith("text/html")) {
    // The app's own pages come from the worker's cache, so the person is sent to one
    // it does not keep, where such a page can show.
    throw new Unreachable(`Something between this device and the hub answered instead of it (a proxy's warning or a Wi-Fi sign-in page). Open ${location.origin}${base}/terms in the browser, follow that page, then try again.`);
  }
  if (response.status === 401 && token) {
    throw new Unpaired("This device is no longer signed in.");
  }
  if (response.status === 507) {
    throw new HubFull("The hub is full: your marks wait on this device.");
  }
  if (response.status === 503) {
    const code = await response.clone().json().then((b) => b.error, () => null);
    if (code === "busy") {
      throw new Busy("The hub is busy: trying again in a moment.", Number(response.headers.get("Retry-After")) || 5);
    }
    if (code) {
      // The hub's own refusal for a while (`mail_paused`, `registration_paused`):
      // its caller tells the person, with the hub's `Retry-After`. A 503 without the
      // hub's JSON is a proxy's or a hub that is down.
      return response;
    }
  }
  if (response.status >= 500) {
    throw new Unreachable(`The hub is not available (${response.status}).`);
  }
  return response;
}

/** A JSON body for `api`. */
export function json(method, body) {
  return { method, headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
}

/** A short name for this browser, e.g. "Chrome on Android" (shown in the library). */
export function deviceName() {
  const ua = navigator.userAgent;
  const browser = [["Edg/", "Edge"], ["Firefox/", "Firefox"], ["Chrome/", "Chrome"], ["Safari/", "Safari"]]
    .find(([needle]) => ua.includes(needle));
  const system = [["iPhone", "iPhone"], ["iPad", "iPad"], ["Android", "Android"], ["Mac OS X", "Mac"], ["Windows", "Windows"], ["Linux", "Linux"]]
    .find(([needle]) => ua.includes(needle));
  return `${browser ? browser[1] : "Browser"}${system ? ` on ${system[1]}` : ""}`;
}

/**
 * Registers a token just issued for an account whose key slots are `slots`
 * (`[{ kind, key_id, key }]`, raw keys zeroed here): its account and library from
 * `GET /api/account`, the keys as non-extractable CryptoKeys and sealed under the
 * device key, `keys` ({ key_id: raw key }) as the first library key generations, and
 * this device's sealed name. A device that held the account before (a reset link
 * redeemed here) keeps the personal key generations it had. The account is shown from
 * now on.
 */
export async function register(issued, slots, keys = {}) {
  const response = await api("account", {}, issued.token);
  if (!response.ok) {
    throw new Error(`The hub did not answer (${response.status}).`);
  }
  const info = await response.json();
  const previous = await account(info.account);
  const accountSlot = slots.find((s) => s.kind === c.ACCOUNT_SLOT);
  if (previous) {
    // The generations this device held stay here (never sealed into a bundle under a
    // reset link's password: S3).
    try {
      for (const kept of await ringSlots(previous)) {
        if (kept.kind === c.PERSONAL_SLOT && !slots.some((s) => s.kind === kept.kind && s.key_id === kept.key_id)) {
          slots.push(kept);
        }
      }
    } catch (e) {
      // Sealed under a device key this browser lost: only the new slots.
    }
  }
  const aes = await c.aesKey(accountSlot.key);
  const mac = await c.macKey(accountSlot.key);
  const { personal, older } = await personalKeys(slots);
  const ring = await sealRing(c.encodeSlots(slots));
  for (const s of slots) {
    s.key.fill(0);
  }
  const imported = {};
  for (const [keyId, key] of Object.entries(keys)) {
    imported[keyId] = await c.aesKey(key);
    key.fill(0);
  }
  const p = await saveAccount({
    account: info.account,
    library: info.library,
    library_name: previous ? previous.library_name : "",
    handle: info.handle,
    name: info.name,
    role: info.role,
    device: issued.device,
    token: issued.token,
    aes,
    mac,
    personal,
    older,
    ring,
    keys: Object.assign({}, previous ? previous.keys : {}, imported),
    devices_seen: previous ? previous.devices_seen : null,
    password_seen: previous ? previous.password_seen : null,
    added_at: previous ? previous.added_at : Date.now(),
  });
  // A best effort: the library shows the name in the account's devices.
  try {
    const name = c.base64url(await c.sealDeviceName(aes, deviceName()));
    await api(`devices/${issued.device}/name`, json("PUT", { name }), issued.token);
  } catch (e) {
    // Unnamed until the next sign-in.
  }
  return p;
}

/** A pairing refused at the device limit: the devices (names opened) and a retry. */
export class PairingLimit extends Error {
  constructor(devices, retry) {
    super("This account has as many devices as the hub allows: remove one to add this one.");
    this.devices = devices;
    this.retry = retry;
  }
}

/**
 * Pairs this browser with an account by the code of a pairing link
 * (`<secret>.<one-time key>`): the hub hands over the pairing's payload, the account's
 * key slots sealed under the one-time key, which never left the link's fragment. At
 * the device limit throws a PairingLimit whose `retry(removeDevice)` pairs again after
 * removing a device. Throws an Error with a message for the reader otherwise.
 */
export async function pair(code) {
  const dot = code.indexOf(".");
  let raw;
  try {
    raw = c.unbase64url(code.slice(dot + 1));
  } catch (e) {
    raw = null;
  }
  const secret = code.slice(0, dot);
  if (dot < 1 || !raw || raw.length !== 32 || !/^[A-Za-z0-9_-]+$/.test(secret)) {
    throw new Error("This pairing link is incomplete. Scan the QR code again, or copy the whole link.");
  }
  const oneTime = await c.aesKey(raw);
  raw.fill(0);
  const attempt = async (removeDevice) => {
    const body = { secret };
    if (removeDevice !== undefined) {
      body.remove_device = removeDevice;
    }
    const response = await api("pair", json("POST", body));
    const answer = await response.json().catch(() => ({}));
    const opened = async () => {
      try {
        return await c.openSlots(oneTime, "pairing", c.unbase64url(answer.payload));
      } catch (e) {
        throw new Error("This pairing code is damaged. Show a new one on your other device.");
      }
    };
    if (response.status === 409 && answer.error === "device_limit") {
      const slots = await opened();
      const accountKey = await c.aesKey(slots[0].key);
      slots.forEach((s) => s.key.fill(0));
      const devices = [];
      for (const d of answer.devices || []) {
        let name = null;
        try {
          name = d.name ? await c.openDeviceName(accountKey, c.unbase64url(d.name)) : null;
        } catch (e) {
          // Unnamed.
        }
        devices.push(Object.assign({}, d, { name }));
      }
      throw new PairingLimit(devices, attempt);
    }
    if (response.status === 403) {
      throw new Error("This pairing code has expired or was used already. Show a new one on your other device.");
    }
    if (response.status === 429) {
      throw new Error("Too many attempts. Wait a minute and try again.");
    }
    if (!response.ok) {
      throw new Error(`The hub refused the pairing (${response.status}).`);
    }
    const slots = await opened();
    const p = await register(answer, slots);
    // A best effort: the device's name for the account's device list.
    return p;
  };
  return attempt(undefined);
}

/** The library key generation `keyId` of account `p` (an AES key), or null. */
export function libraryKey(p, keyId) {
  return (p.keys && p.keys[keyId]) || null;
}

/**
 * Takes the library key generations of the account's `library_key` records into the
 * registry (the library writes them; this reader never does). The account as stored
 * now.
 */
export async function takeLibraryKeys(p) {
  const found = {};
  // The library's name rides with its keys (newest generation wins): a device paired
  // or signed in without an invite learns it here, and a rename reaches it.
  let named = null;
  for (const { id, value } of await records(p, "library_key")) {
    try {
      if (id !== `k${value.key_id}`) {
        continue;
      }
      // An empty name too: the admin took it away, the short address shows.
      if (typeof value.library_name === "string"
        && (!named || value.key_id > named.key_id)) {
        named = { key_id: value.key_id, name: value.library_name };
      }
      if (libraryKey(p, value.key_id)) {
        continue;
      }
      const raw = c.unbase64url(value.key);
      if (raw.length === 32) {
        found[value.key_id] = await c.aesKey(raw);
        raw.fill(0);
      }
    } catch (e) {
      // A broken record: ignored.
    }
  }
  const changes = {};
  if (Object.keys(found).length) {
    changes.keys = Object.assign({}, p.keys, found);
  }
  if (named && named.name !== p.library_name) {
    changes.library_name = named.name;
  }
  if (!Object.keys(changes).length) {
    return p;
  }
  return updateAccount(p, changes);
}

/** Whether `(time, bytes)` of `a` is greater than that of `b`. */
function newer(a, b) {
  if (a.time !== b.time) {
    return a.time > b.time;
  }
  const n = Math.min(a.bytes.length, b.bytes.length);
  for (let i = 0; i < n; i++) {
    if (a.bytes[i] !== b.bytes[i]) {
      return a.bytes[i] > b.bytes[i];
    }
  }
  return a.bytes.length > b.bytes.length;
}

/**
 * The plaintext of record `r` as kept here (`{ kind, id, data, hub_kind?, hub_id? }`):
 * a personal record opened with the personal key (its generation must be this
 * device's), any other with the account key. Throws if it does not open.
 */
async function plainOf(p, r) {
  if (r.hub_kind === c.PERSONAL_KIND) {
    const g = generation(p, c.personalKeyId(r.data));
    if (!g) {
      throw new Error("another generation of the personal key");
    }
    const inner = await c.openPersonal(g.aes, g.mac, r.hub_id, r.data);
    if (inner.kind !== r.kind || inner.id !== r.id) {
      throw new Error("a personal record at another place");
    }
    return inner.plain;
  }
  return c.openRecord(p.aes, r.kind, r.id, r.data);
}

/** `(updated_at, plaintext)` of a sealed record kept here, or null if it does not open. */
async function stamp(p, r) {
  try {
    const bytes = await plainOf(p, r);
    const time = Number(JSON.parse(new TextDecoder().decode(bytes)).updated_at);
    return { time: Number.isFinite(time) ? time : 0, bytes };
  } catch (e) {
    return null;
  }
}

/**
 * A record of the hub (`{ kind, id, seq, data }`) as it is kept here: a personal one
 * under its inner kind and id (opened to learn them), its deletion found by its hub id
 * (`byHub`: hub id → the kept record, or undefined); one of a generation this device
 * does not hold under ["p", hub id].
 */
async function localOf(p, remote, byHub) {
  if (remote.kind !== c.PERSONAL_KIND) {
    return remote;
  }
  const hub = { hub_kind: c.PERSONAL_KIND, hub_id: remote.id, seq: remote.seq, data: remote.data };
  if (!remote.data) {
    const kept = byHub;
    return kept ? Object.assign({ kind: kept.kind, id: kept.id }, hub) : Object.assign({ kind: c.PERSONAL_KIND, id: remote.id }, hub);
  }
  try {
    const g = generation(p, c.personalKeyId(remote.data));
    if (g) {
      const inner = await c.openPersonal(g.aes, g.mac, remote.id, remote.data);
      if (PERSONAL_KINDS.includes(inner.kind)) {
        return Object.assign({ kind: inner.kind, id: inner.id }, hub);
      }
    }
  } catch (e) {
    // Not one of this device's: kept as it is.
  }
  return Object.assign({ kind: c.PERSONAL_KIND, id: remote.id }, hub);
}

function sameBytes(a, b) {
  if (a === b) {
    return true;
  }
  if (!a || !b || a.length !== b.length) {
    return false;
  }
  return a.every((x, i) => x === b[i]);
}

/**
 * Whether the hub's record `remote` replaces this device's `local` copy (both as kept
 * here, data sealed or null), by the instance's rule: the newer `updated_at` wins, on
 * equal times the bytewise larger plaintext (an echo of the same bytes changes
 * nothing). A record the hub deleted (`null`: its book left the shelf) always wins;
 * one that does not open with this account's keys never does (unless nothing is kept
 * at its place: then it is kept as it is, for a key this device may get later).
 */
export async function remoteWins(p, remote, local) {
  if (!remote.data) {
    return true;
  }
  if (remote.kind === INBOX_KIND) {
    // Written by another library through a reply token (V3 Phase 50): kept as it is,
    // opened by access.js.
    return true;
  }
  if (remote.kind === MAIL_KIND) {
    // A letter (V3 Phase 53): kept as it is with the hub's stamp, opened by mail.js.
    return true;
  }
  if (remote.kind === c.PERSONAL_KIND && remote.hub_kind === c.PERSONAL_KIND) {
    // Of another generation: kept as the hub has it.
    return true;
  }
  const r = await stamp(p, remote);
  if (!r) {
    return false;
  }
  if (!local || !local.data) {
    // A deletion made here loses only to a later change (the book put back on the
    // shelf), not to the state it deleted.
    return !(local && Number.isFinite(local.deleted_at) && r.time <= local.deleted_at);
  }
  const l = await stamp(p, local);
  return !l || newer(r, l);
}

/**
 * Whether this device's `local` copy wins over the hub's different record `remote`
 * (both as kept here) by the same rule, so that it goes to the hub again: the hub
 * keeps the last push of a record, and an older one pushed late (a device back
 * online) may have replaced a newer one there; without this the devices that hold
 * the newer one would keep it to themselves. Only records this device writes (the
 * person's own records and the profile), both opening here: never one of another
 * generation or the library's own, a deletion from the hub (the book left the
 * shelf), or an echo of the same bytes.
 */
export async function localWins(p, remote, local) {
  if (!remote.data || !local) {
    return false;
  }
  const own = (remote.hub_kind === c.PERSONAL_KIND && remote.kind !== c.PERSONAL_KIND) || remote.kind === "profile";
  if (!own) {
    return false;
  }
  const r = await stamp(p, remote);
  if (!r) {
    return false;
  }
  if (!local.data) {
    // A deletion made here after the hub's version.
    return Number.isFinite(local.deleted_at) && r.time <= local.deleted_at;
  }
  const l = await stamp(p, local);
  return Boolean(l) && newer(l, r);
}

/** The cursor of account `p`'s last pull (0 before the first). */
async function cursor(p) {
  return (await tx(p, ["state"], "readonly", (t) => done(t.objectStore("state").get("seq")))) || 0;
}

/**
 * Pulls the records changed on the hub since the last pull and merges them into the
 * records store. Returns the number of records that changed here. With `wait` (seconds)
 * the hub holds the first answer until the account changes or `wait` passes (Phase
 * 31.7); `signal` aborts the call. A record kept here that wins over the hub's
 * different one goes to the outbox again (`localWins`) and is pushed at the end.
 */
export async function pull(p, options = {}) {
  const { changed, again } = await pullOnly(p, options);
  if (again > 0) {
    // Best effort: what is not sent now waits in the outbox for the next push.
    await pushOnce(p).catch(() => 0);
  }
  return changed;
}

// How often a page of records is decided again for those changed here meanwhile.
const MERGE_PASSES = 10;

/** `pull` without the push at its end: `{ changed, again }` (`again`: to push again). */
async function pullOnly(p, { wait = 0, signal } = {}) {
  let seq = await cursor(p);
  let changed = 0;
  let again = 0;
  let held = wait > 0 ? `&wait=${wait}` : "";
  for (;;) {
    const response = await api(`sync?since=${seq}${held}`, signal ? { signal } : {}, p.token);
    held = "";
    if (!response.ok) {
      throw new Error(`sync: ${response.status}`);
    }
    const answer = await response.json();
    let left = answer.records.map((r) => Object.assign({
      kind: r.kind, id: r.id, seq: r.seq, data: r.data === null ? null : c.unbase64url(r.data),
    }, r.kind === MAIL_KIND && r.stamp ? { stamp: r.stamp } : {}));
    for (let pass = 0; left.length && pass < MERGE_PASSES; pass++) {
      const merged = await mergePulled(p, left);
      changed += merged.changed;
      again += merged.again;
      left = merged.left;
    }
    if (left.length) {
      break; // Still changing here: the cursor stays, the next pull brings them again.
    }
    // The cursor only after its records: it says which versions were merged here, the
    // base of a push (`pushOnce`).
    await tx(p, ["state"], "readwrite", (t) => {
      const state = t.objectStore("state");
      state.put(answer.seq, "seq");
      if (!answer.more) {
        state.put(Date.now(), "synced_at");
      }
      if (answer.password_changed) {
        state.put(answer.password_changed, "password_changed");
      }
    });
    seq = answer.seq;
    if (!answer.more) {
      break;
    }
  }
  return { changed, again };
}

/**
 * Merges records of the hub into the records store: `{ changed, again, left }`, `left`
 * those to decide once more (changed here meanwhile, or a second record for the same
 * place: a note moved to a new generation and the deletion of its old record).
 */
async function mergePulled(p, fromHub) {
  // A personal record's deletion names only its hub id.
  const deleted = fromHub.filter((r) => r.kind === c.PERSONAL_KIND && !r.data).map((r) => r.id);
  const byHub = await tx(p, ["records"], "readonly", (t) =>
    Promise.all(deleted.map((id) => done(t.objectStore("records").index("hub").get(id)))));
  const kept = new Map(deleted.map((id, i) => [id, byHub[i]]));
  const left = [];
  const raw = [];
  const incoming = [];
  const places = new Set();
  for (const r of fromHub) {
    const remote = await localOf(p, r, kept.get(r.id));
    const place = `${remote.kind}/${remote.id}`;
    if (places.has(place)) {
      left.push(r);
      continue;
    }
    places.add(place);
    raw.push(r);
    incoming.push(remote);
  }
  // Decisions need decrypting, which cannot happen inside a transaction: decide
  // first, then write only where the local record is still what was compared.
  const keys = incoming.map((r) => [r.kind, r.id]);
  const [locals, pending] = await tx(p, ["records", "outbox"], "readonly", (t) => Promise.all([
    Promise.all(keys.map((k) => done(t.objectStore("records").get(k)))),
    Promise.all(keys.map((k) => done(t.objectStore("outbox").get(k)))),
  ]));
  const take = [];
  const keep = [];
  for (let i = 0; i < incoming.length; i++) {
    const remote = incoming[i];
    const local = locals[i];
    if (!remote.data && pending[i] && local && local.data && conditional(local)) {
      // The book left the shelf, but a change made here has not been on the hub yet:
      // it is not lost with the deletion, it goes there.
      continue;
    }
    if (!(await remoteWins(p, remote, local))) {
      if (!pending[i] && (await localWins(p, remote, local))) {
        keep.push(local);
      }
      continue;
    }
    take.push({ raw: raw[i], remote, local: local ? local.data : undefined, pending: Boolean(pending[i]) });
  }
  let changed = 0;
  let again = 0;
  await tx(p, ["records", "outbox"], "readwrite", async (t) => {
    const records = t.objectStore("records");
    const outbox = t.objectStore("outbox");
    const still = await Promise.all(keep.map((local) => done(records.get([local.kind, local.id]))));
    keep.forEach((local, i) => {
      // Unless changed here meanwhile (then it is in the outbox anyway).
      if (still[i] && sameBytes(still[i].data, local.data)) {
        outbox.put({ kind: local.kind, id: local.id });
        again += 1;
      }
    });
    const now = await Promise.all(take.map(({ remote }) => done(records.get([remote.kind, remote.id]))));
    take.forEach(({ raw: r, remote, local, pending: wasPending }, i) => {
      const current = now[i] ? now[i].data : undefined;
      if (!sameBytes(current, local)) {
        left.push(r); // Changed here meanwhile: decided again.
        return;
      }
      if (!sameBytes(current, remote.data)) {
        changed += 1;
      }
      records.put(remote);
      if (wasPending) {
        outbox.delete([remote.kind, remote.id]);
      }
      if (remote.data && remote.hub_kind === c.PERSONAL_KIND && remote.kind !== c.PERSONAL_KIND) {
        // A deletion of this very record waiting here (`moveOlder`) is of an older
        // version: the newer one moves at the next sync.
        records.delete([c.PERSONAL_KIND, remote.hub_id]);
        outbox.delete([c.PERSONAL_KIND, remote.hub_id]);
      }
    });
  });
  return { changed, again, left };
}

// The longest the hub holds a call (its `wait_max`).
export const HELD_S = 25;

/**
 * Waits for account `p` to change on the hub: a pull the hub holds up to `HELD_S`
 * seconds (Phase 31.7). Resolves with "changed" (records changed here, or the
 * cursor moved: this device's own push), "held" (nothing within the hold) or "quick"
 * (answered at once with nothing new: an older hub, or its cap on held calls; the
 * caller waits its own interval before the next). Rejects as `pull` does, and with
 * an `AbortError` when `signal` aborts.
 */
export async function awaitChange(p, signal) {
  const before = await cursor(p);
  const started = Date.now();
  const changed = await pull(p, { wait: HELD_S, signal });
  if (changed > 0 || (await cursor(p)) !== before) {
    return "changed";
  }
  return Date.now() - started < (HELD_S * 1000) / 2 ? "quick" : "held";
}

// Browsers limit the bodies of `keepalive` requests (sent while a page goes away) to
// 64 KiB in all.
const KEEPALIVE_BYTES = 60 * 1024;

/**
 * Whether the hub takes record `r` (as kept here) only if it holds no newer version:
 * the records several devices write, the person's own and the profile.
 */
function conditional(r) {
  return r.hub_kind === c.PERSONAL_KIND || r.kind === "profile";
}

// The most pushes of one `push`: the first, and two after a pull.
const PUSHES = 3;

/**
 * Pushes the records changed here. A record the hub refuses because it holds a newer
 * version (V3 Phase 53.6) is pulled and merged, then what is still newer here is
 * pushed again, at most `PUSHES` times. Returns `{ pushed, changed, refused }`: the
 * records pushed, those the pulls changed here, and those still refused (they wait in
 * the outbox, as does a record changed again while it was on its way). With `keepalive`
 * (the page is being hidden or left) small pushes outlive the page, and nothing is
 * pulled.
 */
export async function push(p, { keepalive = false } = {}) {
  let pushed = 0;
  let changed = 0;
  for (let n = 1; ; n++) {
    const once = await pushOnce(p, { keepalive });
    pushed += once.pushed;
    if (!once.refused || keepalive || n === PUSHES) {
      return { pushed, changed, refused: once.refused };
    }
    changed += (await pullOnly(p)).changed;
  }
}

/** One push of the outbox: `{ pushed, refused }`. */
async function pushOnce(p, { keepalive = false } = {}) {
  const entries = await tx(p, ["outbox"], "readonly", (t) => done(t.objectStore("outbox").getAll()));
  let pushed = 0;
  let refused = 0;
  for (let at = 0; at < entries.length; at += PUSH_BATCH) {
    const batch = entries.slice(at, at + PUSH_BATCH);
    // With the cursor of the same moment: everything up to it was merged into them.
    const [seen, found] = await tx(p, ["records", "state"], "readonly", (t) => Promise.all([
      done(t.objectStore("state").get("seq")),
      Promise.all(batch.map((e) => done(t.objectStore("records").get([e.kind, e.id])))),
    ]));
    const records = found.filter((r) => r && (!r.data || r.data.length <= MAX_RECORD_BYTES));
    if (!records.length) {
      continue;
    }
    // A record without data is a deletion (`null`, as the hub takes it); a personal
    // one goes under its hub kind and id. `base`: the newest version seen here, by a
    // pull (the cursor) or pushed from here since (the record's own `seq`).
    const body = JSON.stringify({
      records: records.map((r) => Object.assign({
        kind: r.hub_kind || r.kind,
        id: r.hub_id || r.id,
        data: r.data ? c.base64url(r.data) : null,
      }, conditional(r) ? { base: Math.max(seen || 0, r.seq || 0) } : {})),
    });
    const response = await api("sync", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body,
      keepalive: keepalive && body.length <= KEEPALIVE_BYTES,
    }, p.token);
    if (!response.ok) {
      const code = response.status === 403 ? await response.json().then((b) => b.error).catch(() => null) : null;
      if (code === "suspended") {
        throw new Suspended("The hub's operator suspended this library or account: changes stay on this device for now.");
      }
      if (code === "deleting") {
        throw new Suspended("Your library deletes your account soon: new changes stay on this device. Export your data in My account.");
      }
      throw new Error(`push: ${response.status}`);
    }
    const answer = await response.json();
    await tx(p, ["records", "outbox"], "readwrite", async (t) => {
      const store = t.objectStore("records");
      const outbox = t.objectStore("outbox");
      const now = await Promise.all(records.map((r) => done(store.get([r.kind, r.id]))));
      const waits = await Promise.all(records.map((r) => done(outbox.get([r.kind, r.id]))));
      records.forEach((r, i) => {
        const seq = answer.seqs[i];
        if (seq === null) {
          refused += 1;
        } else if (now[i] && sameBytes(now[i].data, r.data)) {
          store.put(Object.assign({}, r, { seq }));
          outbox.delete([r.kind, r.id]);
          pushed += 1;
        } else if (now[i] && waits[i] && now[i].hub_id === r.hub_id) {
          // Changed again on top of what was just pushed: that is its base.
          store.put(Object.assign({}, now[i], { seq: Math.max(now[i].seq || 0, seq) }));
        }
      });
    });
  }
  return { pushed, refused };
}

/** Whether changes made here to account `p` wait to be pushed. */
export async function pending(p) {
  return (await waiting(p)) > 0;
}

/** The number of records of account `p` changed here and not pushed yet. */
export function waiting(p) {
  return tx(p, ["outbox"], "readonly", (t) => done(t.objectStore("outbox").count()));
}

/** When a pull last brought account `p` up to date here (ms), or null. */
export async function syncedAt(p) {
  return (await tx(p, ["state"], "readonly", (t) => done(t.objectStore("state").get("synced_at")))) || null;
}

/** The last password change the hub told for account `p` ({ at, via, device }), or null. */
export async function passwordChanged(p) {
  return (await tx(p, ["state"], "readonly", (t) => done(t.objectStore("state").get("password_changed")))) || null;
}

/**
 * Signs this device out of account `p`: the marks made here go out first, then the
 * hub removes the device, then the account is forgotten here. With `offline`, nothing
 * is sent and the account is forgotten here only. Throws what the hub calls throw (a
 * token the hub no longer knows is forgotten all the same).
 */
export async function forgetDevice(p, { offline = false } = {}) {
  if (!offline) {
    try {
      if ((await push(p)).refused) {
        throw new Error("Some changes made here are not on the hub yet. Try again in a moment.");
      }
      const response = await api(`devices/${p.device}`, { method: "DELETE" }, p.token);
      if (!response.ok && response.status !== 404) {
        throw new Error(`The hub did not remove this device (${response.status}).`);
      }
    } catch (e) {
      if (!(e instanceof Unpaired)) {
        throw e;
      }
    }
  }
  await forget(p);
}

/**
 * Record JSON as the instance writes it: keys sorted, compact, raw UTF-8 (serde_json
 * and JSON.stringify escape the same characters).
 */
export function canonical(value) {
  const sorted = {};
  for (const key of Object.keys(value).sort()) {
    sorted[key] = value[key];
  }
  return JSON.stringify(sorted);
}

/** A record of `kind` with inner `id` sealed for the hub: `{ kind, id, data, ... }`. */
async function sealed(p, kind, id, plain) {
  if (!PERSONAL_KINDS.includes(kind)) {
    return { kind, id, data: await c.sealRecord(p.aes, kind, id, plain) };
  }
  if (!p.personal) {
    throw new NoPersonalKey("Your notes and places are kept on your other devices; this one cannot make new ones until it has your personal key.");
  }
  const hubId = await c.personalId(p.personal.mac, kind, id);
  const data = await c.sealPersonal(p.personal.aes, p.personal.key_id, hubId, kind, id, plain);
  return { kind, id, hub_kind: c.PERSONAL_KIND, hub_id: hubId, data };
}

/**
 * Puts `record`, changed here, in the place of the one kept in `records` (an object
 * store of an open transaction). It keeps that one's `seq`, the version of the hub's it
 * is based on (`pushOnce`), unless it goes under another hub id (a new generation).
 */
async function putLocal(records, record) {
  const before = await done(records.get([record.kind, record.id]));
  const seq = before && before.hub_id === record.hub_id ? before.seq : null;
  records.put(Object.assign({}, record, { seq: seq || null }));
}

/**
 * Writes record `id` of `kind` changed here (sealed: an annotation, position or own
 * shelf entry under the personal key, anything else under the account key), to be
 * pushed. Throws a NoPersonalKey on a device without the personal key (a position is
 * then not kept, silently).
 */
export async function write(p, kind, id, value) {
  const plain = new TextEncoder().encode(canonical(value));
  if (kind === "position" && !p.personal) {
    // The place is not kept on such a device: no error at every page turn.
    return;
  }
  const record = await sealed(p, kind, id, plain);
  await tx(p, ["records", "outbox"], "readwrite", async (t) => {
    await putLocal(t.objectStore("records"), record);
    t.objectStore("outbox").put({ kind, id });
  });
}

/**
 * Deletes record `id` of `kind` here (a tombstone, `data` null) and queues the
 * deletion for the hub. Used for an own shelf entry (a book file's book): it leaves
 * the Bookshelf on every device of the account, and the library completes the removal.
 */
export async function remove(p, kind, id) {
  const deletedAt = Math.floor(Date.now() / 1000);
  const hub = PERSONAL_KINDS.includes(kind) && p.personal
    ? { hub_kind: c.PERSONAL_KIND, hub_id: await c.personalId(p.personal.mac, kind, id) }
    : {};
  await tx(p, ["records", "outbox"], "readwrite", async (t) => {
    await putLocal(t.objectStore("records"), Object.assign({ kind, id, data: null, deleted_at: deletedAt }, hub));
    t.objectStore("outbox").put({ kind, id });
  });
}

/**
 * Takes the book with `contentKey` off account `p`'s Bookshelf: a book the library
 * delivered gets a `shelf_release` (the library takes it down and deletes its
 * delivery), an own shelf entry is deleted.
 */
export async function takeOff(p, contentKey) {
  const deliveryId = await c.shelfId(p.mac, contentKey);
  if (await get(p, "delivery", deliveryId)) {
    await write(p, "shelf_release", deliveryId, {
      content_key: c.base64url(contentKey),
      released_at: Math.floor(Date.now() / 1000),
      updated_at: Math.floor(Date.now() / 1000),
    });
  }
  const own = c.contentId(contentKey);
  if (await get(p, "shelf_item", own)) {
    await remove(p, "shelf_item", own);
  }
}

/**
 * Moves account `p`'s personal records sealed under an older generation this device
 * holds to the newest (V3 Phase 43, S4): each is sealed again under the newest (a new
 * hub id) and its old hub id deleted, so in the end one generation holds everything.
 * Returns how many moved.
 */
export async function moveOlder(p) {
  if (!p.personal || !(p.older || []).length) {
    return 0;
  }
  const all = await tx(p, ["records"], "readonly", (t) => done(t.objectStore("records").getAll()));
  const old = all.filter((r) => r.hub_kind === c.PERSONAL_KIND && r.data && r.kind !== c.PERSONAL_KIND
    && c.personalKeyId(r.data) !== p.personal.key_id);
  let moved = 0;
  const deletedAt = Math.floor(Date.now() / 1000);
  for (const r of old) {
    let plain;
    try {
      plain = await plainOf(p, r);
    } catch (e) {
      continue;
    }
    const record = Object.assign({ seq: null }, await sealed(p, r.kind, r.id, plain));
    const gone = { kind: c.PERSONAL_KIND, id: r.hub_id, hub_kind: c.PERSONAL_KIND, hub_id: r.hub_id, data: null, deleted_at: deletedAt };
    await tx(p, ["records", "outbox"], "readwrite", async (t) => {
      const records = t.objectStore("records");
      const now = await done(records.get([r.kind, r.id]));
      if (!now || !sameBytes(now.data, r.data)) {
        return; // Changed meanwhile: moved at the next sync if still old.
      }
      records.put(record);
      records.put(Object.assign({ seq: now.seq || null }, gone));
      t.objectStore("outbox").put({ kind: r.kind, id: r.id });
      t.objectStore("outbox").put({ kind: c.PERSONAL_KIND, id: r.hub_id });
      moved += 1;
    });
  }
  return moved;
}

/**
 * The personal records of account `p` kept as the hub has them because this device
 * holds no key for them (older generations, S4): `{ count, newest }`, `newest` the
 * highest generation any personal record here was sealed under (0 without one).
 */
export async function olderData(p) {
  const all = await tx(p, ["records"], "readonly", (t) => done(t.objectStore("records").getAll()));
  let count = 0;
  let newest = 0;
  for (const r of all) {
    if (r.hub_kind !== c.PERSONAL_KIND || !r.data) {
      continue;
    }
    try {
      newest = Math.max(newest, c.personalKeyId(r.data));
    } catch (e) {
      // Not a personal record this reader reads.
    }
    if (r.kind === c.PERSONAL_KIND) {
      count += 1;
    }
  }
  return { count, newest };
}

/**
 * **Forget old data** (S4): deletes on the hub every personal record of account `p`
 * this device holds no key for. Returns how many go (pushed with the next sync).
 */
export async function forgetOlder(p) {
  const deletedAt = Math.floor(Date.now() / 1000);
  return tx(p, ["records", "outbox"], "readwrite", async (t) => {
    const records = t.objectStore("records");
    const opaque = await done(records.getAll(IDBKeyRange.bound([c.PERSONAL_KIND, ""], [c.PERSONAL_KIND, "￿"])));
    let n = 0;
    for (const r of opaque) {
      if (!r.data) {
        continue;
      }
      records.put(Object.assign({}, r, { data: null, deleted_at: deletedAt }));
      t.objectStore("outbox").put({ kind: r.kind, id: r.id });
      n += 1;
    }
    return n;
  });
}

/**
 * Every opened personal record of account `p` (`{ kind, id, value }`, the deleted
 * ones left out): what **Export personal data** writes.
 */
export async function personalRecords(p) {
  const out = [];
  for (const kind of PERSONAL_KINDS) {
    for (const { id, value } of await records(p, kind)) {
      out.push({ kind, id, value });
    }
  }
  return out;
}

/**
 * **Import** (V3 Phase 43): merges records `[{ kind, id, record }]` of an export into
 * account `p` by the rule of the sync (the newer `updated_at` wins; an equal time
 * keeps what is here); returns how many changed here (pushed with the next sync).
 */
export async function importRecords(p, incoming) {
  let changed = 0;
  for (const r of incoming) {
    if (!PERSONAL_KINDS.includes(r.kind)) {
      continue;
    }
    const here = await get(p, r.kind, r.id);
    if (here && Number(here.updated_at) >= Number(r.record.updated_at)) {
      continue;
    }
    await write(p, r.kind, r.id, r.record);
    changed += 1;
  }
  return changed;
}

/** The opened record `id` of `kind`, or null. */
export async function get(p, kind, id) {
  const r = await tx(p, ["records"], "readonly", (t) => done(t.objectStore("records").get([kind, id])));
  if (!r || !r.data) {
    return null;
  }
  try {
    return JSON.parse(new TextDecoder().decode(await plainOf(p, r)));
  } catch (e) {
    return null;
  }
}

/** The `inbox` records kept here, sealed: `[{ id, data }]` (V3 Phase 50). */
export async function inbox(p) {
  const all = await tx(p, ["records"], "readonly", (t) =>
    done(t.objectStore("records").getAll(IDBKeyRange.bound([INBOX_KIND, ""], [INBOX_KIND, "￿"]))));
  return all.filter((r) => r.data).map((r) => ({ id: r.id, data: r.data }));
}

/** The libraries account `p` has access to: their `access` records (access.js). */
export async function grants(p) {
  return (await records(p, "access").catch(() => []))
    .map((r) => r.value)
    .filter((v) => v && v.grant && v.state === "granted");
}

/** Account `p`'s letters as the hub delivered them: `{ id, data, stamp }`. */
export async function mailRecords(p) {
  const all = await tx(p, ["records"], "readonly", (t) =>
    done(t.objectStore("records").getAll(IDBKeyRange.bound([MAIL_KIND, ""], [MAIL_KIND, "￿"]))));
  return all.filter((r) => r.data && r.stamp).map((r) => ({ id: r.id, data: r.data, stamp: r.stamp }));
}

/** The opened records of `kind` (deleted and unreadable ones left out). */
export async function records(p, kind) {
  const all = await tx(p, ["records"], "readonly", (t) =>
    done(t.objectStore("records").getAll(IDBKeyRange.bound([kind, ""], [kind, "￿"]))));
  const out = [];
  for (const r of all) {
    if (!r.data) {
      continue;
    }
    try {
      out.push({ id: r.id, value: JSON.parse(new TextDecoder().decode(await plainOf(p, r))) });
    } catch (e) {
      // Not sealed for this account at this place: ignored, as the instance does.
    }
  }
  return out;
}

/**
 * The shelf: the books the library delivered (their `delivery` records, unless this
 * account released them since) and the person's own shelf entries (books opened from
 * a link or a book file), one per book (the newer one when both are there), each with
 * its position (if any).
 */
export async function shelf(p) {
  const byBook = new Map();
  const positions = new Map((await records(p, "position")).map((r) => [r.id, r.value]));
  const released = new Map((await records(p, "shelf_release")).map((r) => [r.id, r.value]));
  const add = (value) => {
    const book = value.content_key;
    const earlier = byBook.get(book);
    if (!earlier || Number(value.updated_at) > Number(earlier.updated_at)) {
      byBook.set(book, value);
    }
  };
  for (const { id, value } of await records(p, "delivery")) {
    try {
      const contentKey = c.unbase64url(value.content_key);
      if ((await c.shelfId(p.mac, contentKey)) !== id || typeof value.publication !== "string") {
        continue;
      }
      const release = released.get(id);
      if (release && Number(release.released_at) >= Number(value.updated_at)) {
        continue;
      }
      add(value);
    } catch (e) {
      // A broken item: left out.
    }
  }
  let lenders = null;
  for (const { id, value } of await records(p, "shelf_item")) {
    try {
      if (c.contentId(c.unbase64url(value.content_key)) !== id || typeof value.publication !== "string") {
        continue;
      }
      if (value.kind === LENT_KIND) {
        // A copy another library shares (V3 Phase 52): read with the read token of
        // the access to it, while there is one (the copy kept here serves anyway).
        lenders = lenders || new Map((await grants(p)).map((v) => [v.library, v.grant.read_token]));
        lend(value.publication, lenders.get(value.from) || "", value.hub);
      }
      add(value);
    } catch (e) {
      // A broken item: left out.
    }
  }
  return Array.from(byBook.values(), (value) =>
    Object.assign({}, value, { position: positions.get(value.content_key) || null }));
}

// The Service Worker's cache of publication blobs (sw.js).
const BLOBS = "shelfgauge-blobs";

/** The `kind` of a shelf item of a copy another library shares (V3 Phase 52). */
export const LENT_KIND = "lent";

// The copies other libraries share, known here: publication id → `{ token, hub }`, the
// read token (may be "": the access ended, the copy kept here still serves) and the
// library's hub (null: this one).
const lentCopies = new Map();

/** Notes that publication `id` is a shared copy on `hub`, read with `readToken`. */
export function lend(id, readToken, hub = null) {
  lentCopies.set(id, { token: readToken, hub: hub || null });
}

/** Whether publication `id` is a copy another library shares. */
export function isLent(id) {
  return lentCopies.has(id);
}

/** The API path of blob `path` of publication `id` (under `/api/`). */
function blobPath(id, path) {
  return `${lentCopies.has(id) ? "lent" : "pub"}/${id}/${path}`;
}

/** The cache key of blob `path` of publication `id`. */
function blobUrl(id, path) {
  return `${location.origin}${base}/api/${blobPath(id, path)}`;
}

/** The publication id of a cached blob's URL, or null. */
function blobPublication(url) {
  const m = new URL(url).pathname.match(/\/api\/(?:pub|lent)\/([0-9a-f]{32})\//);
  return m ? m[1] : null;
}

/** Deletes the cached blobs of every publication `drop(id)` says. */
export async function dropBlobs(drop) {
  if (!("caches" in self)) {
    return;
  }
  const cache = await caches.open(BLOBS);
  for (const request of await cache.keys()) {
    const id = blobPublication(request.url);
    if (id && drop(id)) {
      await cache.delete(request);
    }
  }
}

/** The publications of account `p` with a cached manifest and every part. */
export async function offline(p) {
  const found = new Set();
  if (!("caches" in self)) {
    return found;
  }
  const cache = await caches.open(BLOBS);
  for (const request of await cache.keys()) {
    const id = blobPublication(request.url);
    if (id) {
      found.add(id);
    }
  }
  const complete = new Set();
  for (const id of found) {
    if (await tx(p, ["state"], "readonly", (t) => done(t.objectStore("state").get(`offline:${id}`)))) {
      complete.add(id);
    }
  }
  return complete;
}

/** Whether the blob at `path` of publication `id` is in the cache. */
export async function cached(id, path) {
  if (!("caches" in self)) {
    return false;
  }
  return Boolean(await (await caches.open(BLOBS)).match(blobUrl(id, path)));
}

/** The paths of `paths` whose blob of publication `id` is not in the cache, in order. */
export async function missing(id, paths) {
  if (!("caches" in self)) {
    return [...paths];
  }
  const cache = await caches.open(BLOBS);
  const out = [];
  for (const path of paths) {
    if (!(await cache.match(blobUrl(id, path)))) {
      out.push(path);
    }
  }
  return out;
}

/**
 * Deletes every downloaded hub publication (they download again when opened), for
 * every account held here. Book file copies stay.
 */
export async function removeDownloads() {
  await dropBlobs(() => true);
  for (const p of await accounts()) {
    await forgetOffline(p);
  }
}

async function forgetOffline(p) {
  await tx(p, ["state"], "readwrite", async (t) => {
    const state = t.objectStore("state");
    for (const key of await done(state.getAllKeys())) {
      if (typeof key === "string" && key.startsWith("offline:")) {
        state.delete(key);
      }
    }
  });
}

/**
 * What this site keeps here: `{ usage, quota, persisted }` (bytes; null where the
 * browser does not say).
 */
export async function storageInfo() {
  const info = { usage: null, quota: null, persisted: null };
  try {
    if (navigator.storage && navigator.storage.estimate) {
      const estimate = await navigator.storage.estimate();
      info.usage = Number.isFinite(estimate.usage) ? estimate.usage : null;
      info.quota = Number.isFinite(estimate.quota) ? estimate.quota : null;
    }
    if (navigator.storage && navigator.storage.persisted) {
      info.persisted = await navigator.storage.persisted();
    }
  } catch (e) {
    // Not offered here.
  }
  return info;
}

/** Notes that every blob of publication `id` (book `contentKey`) of account `p` is cached. */
export function markOffline(p, id, contentKey) {
  return tx(p, ["state"], "readwrite", (t) => t.objectStore("state").put({ content_key: contentKey }, `offline:${id}`));
}

/**
 * The publications of account `p` marked as kept whole here → their content key
 * (null for a mark of an older reader).
 */
export async function offlineMarks(p) {
  const marks = new Map();
  await tx(p, ["state"], "readonly", async (t) => {
    const state = t.objectStore("state");
    const keys = (await done(state.getAllKeys())).filter((key) => typeof key === "string" && key.startsWith("offline:"));
    const values = await Promise.all(keys.map((key) => done(state.get(key))));
    keys.forEach((key, n) => {
      const value = values[n];
      marks.set(key.slice(8), value && typeof value.content_key === "string" ? value.content_key : null);
    });
  });
  return marks;
}

/** Forgets the offline marks of the publications `ids` of account `p`. */
export function forgetMarks(p, ids) {
  return tx(p, ["state"], "readwrite", (t) => {
    const state = t.objectStore("state");
    for (const id of ids) {
      state.delete(`offline:${id}`);
    }
  });
}

/** Whether the hub's operator took publication `id` down (`410` for its manifest). */
export async function takenDown(p, id) {
  if (lentCopies.has(id)) {
    return false; // A shared copy is never asked for again, taken down or not.
  }
  const response = await api(`pub/${id}/manifest`, {}, p.token);
  return response.status === 410;
}

// The manifests of other hubs asked for again in this page's life.
const askedAgain = new Set();

/** Tells of a shared copy its hub's operator took down (`taken-down`, `detail` its id). */
export const takedowns = new EventTarget();

/**
 * `blob` of a copy a library of another hub shares: kept here, else read there. The
 * Service Worker does this for this hub's blobs only; the copies are in its cache, so
 * that they are counted and dropped alike.
 */
async function blobElsewhere(id, path, { token, hub }) {
  const cache = "caches" in self ? await caches.open(BLOBS) : null;
  const fetched = async () => {
    const response = await readShared(hub, token, blobPath(id, path));
    if (response.status === 410) {
      await dropBlobs((x) => x === id);
      return { down: true };
    }
    if ([401, 404].includes(response.status)) {
      return { data: null };
    }
    if (!response.ok || response.headers.get("Content-Type") !== "application/octet-stream") {
      throw new Error(`${path}: ${response.status}`);
    }
    const kept = response.clone();
    // A full storage only means no offline copy.
    await cache?.put(blobUrl(id, path), kept).catch(() => {});
    return { data: new Uint8Array(await response.arrayBuffer()) };
  };
  const kept = cache && await cache.match(blobUrl(id, path));
  if (!kept) {
    return token ? (await fetched()).data || null : null;
  }
  if (path === "manifest" && token && mayRead(hub) && !askedAgain.has(id)) {
    askedAgain.add(id);
    fetched().then(({ down }) => {
      if (down) {
        takedowns.dispatchEvent(new CustomEvent("taken-down", { detail: id }));
      }
    }, () => {});
  }
  return new Uint8Array(await kept.arrayBuffer());
}

/**
 * Fetches blob `path` of publication `id` (raw ciphertext); null if it is gone (and
 * not kept here: the Service Worker serves a kept copy instead of a `404`).
 */
export async function blob(p, id, path) {
  const shared = lentCopies.get(id);
  if (shared && shared.hub) {
    return blobElsewhere(id, path, shared);
  }
  const lent = shared && shared.token;
  // A shared copy is read with the read token: its `401` means the access ended,
  // never that this device was signed out (`api` would forget the account).
  const response = lent === undefined ? await api(blobPath(id, path), {}, p.token) : await api(blobPath(id, path), lent ? { headers: { Authorization: `Bearer ${lent}` } } : {});
  // A shared copy gone from the hub, or its access ended, when not kept here.
  if (response.status === 404 || response.status === 410 || (lent !== undefined && response.status === 401)) {
    return null;
  }
  if (!response.ok) {
    throw new Error(`${path}: ${response.status}`);
  }
  return new Uint8Array(await response.arrayBuffer());
}

/**
 * A book file's snapshot (`{ kind, id, data }` as pushed: a `delivery`, personal
 * records `p`) as kept here; personal records this device cannot open are left out.
 */
export async function snapshotRecords(p, snapshot) {
  const out = [];
  for (const r of snapshot) {
    const kept = await localOf(p, Object.assign({ seq: null }, r), undefined);
    if (kept.kind !== c.PERSONAL_KIND && r.data) {
      out.push(kept);
    }
  }
  return out;
}

/**
 * Merges the sealed records of a book file's snapshot (as kept here, see
 * `snapshotRecords`) into the records store, by the pull rule; they are the library's
 * own records, so they are not pushed. A record this device knows as deleted (its book
 * left the shelf) is not brought back, unless `revive` (the book goes back on the
 * shelf with the file): then it replaces the deletion and is pushed.
 */
export async function mergeSnapshot(p, incoming, { revive }) {
  const keys = incoming.map((r) => [r.kind, r.id]);
  const locals = await tx(p, ["records"], "readonly", (t) =>
    Promise.all(keys.map((k) => done(t.objectStore("records").get(k)))));
  const take = [];
  for (let i = 0; i < incoming.length; i++) {
    const remote = incoming[i];
    const local = locals[i];
    if (local && !local.data) {
      if (revive && await stamp(p, remote)) {
        take.push({ remote, local: null, push: true });
      }
      continue;
    }
    if (await remoteWins(p, remote, local)) {
      take.push({ remote, local: local ? local.data : undefined, push: false });
    }
  }
  await tx(p, ["records", "outbox"], "readwrite", async (t) => {
    const records = t.objectStore("records");
    const now = await Promise.all(take.map(({ remote }) => done(records.get([remote.kind, remote.id]))));
    for (const [i, { remote, local, push }] of take.entries()) {
      const current = now[i] ? now[i].data : undefined;
      if (!sameBytes(current, local)) {
        continue; // Changed meanwhile.
      }
      await putLocal(records, remote);
      if (push) {
        t.objectStore("outbox").put({ kind: remote.kind, id: remote.id });
      }
    }
  });
}

/** Keeps a book file's copy of account `p`: its row and its sealed blobs. */
export function saveCopy(p, copy, blobs) {
  return tx(p, ["copies", "files"], "readwrite", (t) => {
    t.objectStore("copies").put(copy);
    const files = t.objectStore("files");
    for (const { path, blob } of blobs) {
      files.put({ publication: copy.publication, path, blob });
    }
  });
}

/** The books of account `p` opened from files on this device. */
export function copies(p) {
  return tx(p, ["copies"], "readonly", (t) => done(t.objectStore("copies").getAll()));
}

/** The copy of publication `id` of account `p`, or null. */
export function copy(p, id) {
  return tx(p, ["copies"], "readonly", (t) => done(t.objectStore("copies").get(id))).then((x) => x || null);
}

/** The sealed blob at `path` of copy `id` of account `p`; null if it is not here. */
export async function copyBlob(p, id, path) {
  const row = await tx(p, ["files"], "readonly", (t) => done(t.objectStore("files").get([id, path])));
  return row ? new Uint8Array(await row.blob.arrayBuffer()) : null;
}

/** Deletes the copies of account `p` (and their blobs) that `drop(copy)` says. */
export async function dropCopies(p, drop) {
  const gone = (await copies(p)).filter(drop).map((x) => x.publication);
  if (!gone.length) {
    return;
  }
  await tx(p, ["copies", "files"], "readwrite", (t) => {
    const files = t.objectStore("files");
    for (const id of gone) {
      t.objectStore("copies").delete(id);
      files.delete(IDBKeyRange.bound([id, ""], [id, "\uffff"]));
    }
  });
}

/** Asks the browser to keep this site's data under storage pressure (best effort). */
export async function navigatorPersist() {
  try {
    if (navigator.storage && navigator.storage.persist && !(await navigator.storage.persisted())) {
      await navigator.storage.persist();
    }
  } catch (e) {
    // Not offered here.
  }
}

// ---- Reads from other hubs (V3 Phase 59) --------------------------------------
//
// The catalog and the shared books of a library of another hub are read there directly,
// with the grant's read token alone. A page may connect only to the hubs its
// Content-Security-Policy names: this hub says which (`reads_from` of `GET /api/account`:
// those of the libraries this account has access to, as far as the operator exchanges
// with them), the list is kept in the cache READS, and the Service Worker puts it into
// each page it serves (sw.js), with the same list in `data-reads` of the body.

const READS = "shelfgauge-reads";
const READS_MS = 86400000;
// How long another hub may take to begin its answer.
const READ_TIMEOUT_MS = 60000;

function readsKey(p) {
  return `${location.origin}${base}/reads/${p.account}`;
}

/** The origin of `hub` among `origins`, or undefined. */
function originOf(hub, origins) {
  return origins.find((origin) => origin.slice(origin.indexOf("://") + 3) === hub);
}

/** Whether this page may read from `hub` (null: this one). */
export function mayRead(hub) {
  return !hub || Boolean(originOf(hub, (document.body.dataset.reads || "").split(" ")));
}

/**
 * Reads `path` (under `/api/`) of `hub` (null: this one) with the read token `token`
 * alone: a `401` means that the access ended, not that this device is signed out. Throws
 * Unreachable for a hub that is away, or that this page may not read from yet.
 */
export async function readShared(hub, token, path, headers = {}) {
  let from = base;
  if (hub) {
    from = originOf(hub, (document.body.dataset.reads || "").split(" "));
    if (!from) {
      throw new Unreachable(`This page cannot read from ${hub} yet.`);
    }
  }
  const silent = new AbortController();
  const timer = hub ? setTimeout(() => silent.abort(), READ_TIMEOUT_MS) : 0;
  const response = await fetch(`${from}/api/${path}`, {
    headers: Object.assign({ Authorization: `Bearer ${token}` }, headers),
    cache: "no-store",
    credentials: hub ? "omit" : "same-origin",
    signal: silent.signal,
  }).catch((e) => {
    throw silent.signal.aborted ? new Unreachable("The hub does not answer.") : e;
  }).finally(() => clearTimeout(timer));
  if ((response.headers.get("Content-Type") || "").startsWith("text/html") || response.status >= 500) {
    throw new Unreachable(`The hub is not available (${response.status}).`);
  }
  return response;
}

/**
 * Brings the list of hubs account `p` reads from up to date, for the pages opened from
 * now on: asked of the hub when a library's hub is not on it, and once a day; with `now`
 * always. Returns the origins.
 */
export async function refreshReads(p, now = false) {
  if (!("caches" in self)) {
    return [];
  }
  const hubs = [...new Set((await grants(p)).map((v) => v.hub).filter(Boolean))];
  const cache = await caches.open(READS);
  if (!hubs.length) {
    await cache.delete(readsKey(p));
    return [];
  }
  const kept = await cache.match(readsKey(p)).then((r) => r && r.json());
  if (!now && kept && hubs.every((h) => kept.asked.includes(h)) && Date.now() - kept.at < READS_MS) {
    return kept.origins;
  }
  const response = await api("account", {}, p.token);
  if (!response.ok) {
    return kept ? kept.origins : [];
  }
  const origins = (await response.json()).reads_from || [];
  await cache.put(readsKey(p), new Response(JSON.stringify({ origins, asked: hubs, at: Date.now() })));
  return origins;
}

/**
 * Whether this page may read from `hub`. A page opened before the hub was on the list of
 * account `p` is loaded once more, and the call then never returns.
 */
export async function ensureReads(p, hub) {
  const tried = `shelfgauge-reads-${hub}`;
  if (mayRead(hub)) {
    sessionStorage.removeItem(tried);
    return true;
  }
  const origins = await refreshReads(p, true).catch(() => []);
  if (!originOf(hub, origins) || !navigator.serviceWorker?.controller || sessionStorage.getItem(tried)) {
    return false;
  }
  sessionStorage.setItem(tried, "1");
  location.reload();
  return new Promise(() => {});
}

// ---- The library's catalog (showcase.js) --------------------------------------

/** The catalog value at `key` ("index", "c/<n>", "t/<cover id>"), or null. */
export async function catalogGet(p, key) {
  const value = await tx(p, ["catalog"], "readonly", (t) => done(t.objectStore("catalog").get(key)));
  return value === undefined ? null : value;
}

/** The catalog's keys. */
export function catalogKeys(p) {
  return tx(p, ["catalog"], "readonly", (t) => done(t.objectStore("catalog").getAllKeys()));
}

/** Writes `put` (`[[key, value]]`) and deletes `drop` (keys) in one transaction. */
export function catalogWrite(p, put, drop = []) {
  return tx(p, ["catalog"], "readwrite", (t) => {
    const catalog = t.objectStore("catalog");
    for (const key of drop) {
      catalog.delete(key);
    }
    for (const [key, value] of put) {
      catalog.put(value, key);
    }
  });
}

/**
 * This person's records of the book with `contentKey` as they are pushed, for a book
 * file's snapshot (as the library's `book_file::snapshot`): the library's delivery,
 * the own shelf entry, the annotations and the position (personal records under their
 * hub kind and id), `{ kind, id, data }` with the data base64url; deleted and too
 * large ones left out.
 */
export async function bookRecords(p, contentKey) {
  const deliveryId = await c.shelfId(p.mac, contentKey);
  const own = c.contentId(contentKey);
  const raw = await tx(p, ["records"], "readonly", (t) => done(t.objectStore("records").getAll()));
  const out = [];
  const add = (r) => {
    if (r && r.data && r.data.length <= MAX_RECORD_BYTES) {
      out.push({ kind: r.hub_kind || r.kind, id: r.hub_id || r.id, data: c.base64url(r.data) });
    }
  };
  add(raw.find((r) => r.kind === "delivery" && r.id === deliveryId));
  add(raw.find((r) => r.kind === "shelf_item" && r.id === own));
  const notes = [];
  for (const r of raw.filter((r) => r.kind === "annotation" && r.data)) {
    try {
      const value = JSON.parse(new TextDecoder().decode(await plainOf(p, r)));
      if (value.content_key === own) {
        notes.push(r);
      }
    } catch (e) {
      // Not this account's: left out.
    }
  }
  notes.sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
  notes.forEach(add);
  add(raw.find((r) => r.kind === "position" && r.id === own));
  return out;
}
