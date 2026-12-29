// The library's Showcase in the hub reader (`/showcase`, Phase 31): the catalog of the
// books in the folders the library's admin opened, kept on this device and searched
// offline, with "Get this book" for any of them.
//
// The catalog comes from the hub sealed (crypto.js; the Rust side is
// crates/shelfgauge-core/src/catalog/ and src/hub_client/catalog_sync.rs): the index
// first (its header holds the catalog key sealed under the library key), then the
// chunks whose hash changed. The WASM module (LibraryCatalog) checks every chunk
// against the index, refuses an index older than the one kept here, and searches and
// lists with the library's own folding. A chunk that does not match means the library
// is uploading a new catalog: what is kept here stays until the next try.
//
// "Get this book" writes a `book_request` record into the person's account; the
// library publishes the book onto their shelf within seconds while its computer is
// on (the hub wakes its held check, Phase 31.7), or refuses it (`refused` with a
// reason). The record is the request's receipt (V3 Phase 45): the library marks it
// `seen` when it takes it up. While the library is off, the page says when it is
// usually online: its contact window, from the catalog's index (UTC hours of the
// week, shown in local time; none when the library does not show when it is online). The reading view asks the same way for a shelf book whose copy on the hub
// is gone (Phase 31.6, hub.js). A book card shows the book's thumbnail: kept here,
// else fetched from the hub (the library uploads them ahead), else asked for with a
// `cover_request` record and fetched once more when the library answered it. While
// something waits, the page holds a pull open (`store.awaitChange`) instead of
// asking on a timer, and lets go of it while hidden. "Download book file" makes a
// book file here from a published book's blobs (bookfile.js). Text from the catalog
// goes into the page as text only (`textContent`), never as markup.
//
// Other libraries (V3 Phase 51): with `from=<library id>`, the page shows the catalog
// a library that granted this account access shows to other libraries (`a/` on the
// hub), read with the grant's read token alone (`/api/audience/…`, no device token)
// and opened with the audience key the grant and later `audience_key` messages carry
// (access.js). It is kept here under `x/<library id>/…` with its own floor, and
// forgotten when the access ends. A switch at the top leads from one library to
// another; such a catalog has no "Get this book" yet (Phase 52), no thumbnails asked
// for, and says what is new since the last visit on this device.
import * as access from "./access.js";
import * as bookfile from "./bookfile.js";
import * as c from "./crypto.js";
import * as store from "./store.js";

const base = store.base;
const PAGE_SIZE = 50;
// The pause before the next look when the hub answered at once with nothing new (an
// older hub, its cap on held calls) or could not be reached.
const POLL_MS = 15000;
// How long the page waits for the thumbnails it asked for.
const COVER_WAIT_MS = 180000;
// The largest thumbnail opened.
const MAX_THUMBNAIL = 1024 * 1024;

let ui;
let wasm = null;
// { cat, generation, entries, key } of the catalog shown.
let shown = null;
let p = null;
let status = "";
// Book ids (hex) on the person's shelf → publication id.
let shelved = new Map();
// Book ids (hex) → the request record's value.
let requests = new Map();
let pollTimer = null;
// The held look running now, to abort it when the page is hidden.
let pollAbort = null;
// Thumbnails asked for and not answered yet: cover id → [entry, placeholder].
const coversWaiting = new Map();
let coversAskedAt = 0;
// When the library's computer last checked in with the hub (Unix seconds), or null
// (it does not let its members know, or the hub restarted since).
let onlineAt = null;
// A check older than this means the computer is not on now (it checks every 30 s;
// the hub keeps the minute).
const ONLINE_WITHIN_S = 150;

const encoder = new TextEncoder();

// The other library shown (V3 Phase 51): `{ library, name, address, readToken, keys,
// hub, id, since, value }` (`hub`: another hub, or null; `id`: its id there; `since`: the last visit on this device, ms, or 0; `value`: the
// `access` record, with the books asked for, V3 Phase 52), or null for the home
// library's Showcase.
let other = null;

/** The keys of the catalog shown in the account's `catalog` store: a prefix. */
function keep(path) {
  return keptAs(path, other && other.library);
}

/** `path` of the catalog of library `library` (null: the account's own) in that store. */
function keptAs(path, library) {
  return library ? `x/${library}/${path}` : path;
}

/**
 * Forgets the catalog of library `library` kept here for account `account` (its access
 * ended, was given up, or forgotten).
 */
export async function forgetOther(account, library) {
  const prefix = `x/${library}/`;
  const drop = (await store.catalogKeys(account)).filter((k) => String(k).startsWith(prefix));
  if (drop.length) {
    await store.catalogWrite(account, [], drop);
  }
}

/**
 * Fetches `path` of the audience catalog of the library shown, from its hub, with the
 * grant's read token alone. A 401 means the access ended (`removed`).
 */
function audienceFetch(path, headers = {}) {
  return store.readShared(other.hub, other.readToken, `audience/${path}`, headers);
}

/** The catalog book id of a content key: SHA-256("sg-catalog book" ‖ 0 ‖ key), 16 bytes, hex. */
export async function bookId(contentKey) {
  const data = new Uint8Array(16 + contentKey.length);
  data.set(encoder.encode("sg-catalog book\0"));
  data.set(contentKey, 16);
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", data));
  return c.hex(digest.subarray(0, 16));
}

async function loadWasm() {
  if (!wasm) {
    wasm = await import("./pkg/shelfgauge.js");
    await wasm.default();
  }
  return wasm;
}

// The catalogs kept here that `inCatalog` opened: account id and library →
// { generation, ready }, `ready` the opening (the catalog, or null), shared by calls
// that overlap (each shelf redraw asks). Within a page's life the shelf does not fetch
// a newer catalog, so one kept is not freed: a call may still be using it.
const keptCatalogs = new Map();

/** The library a shelf item was shared by, or null (a book of the person's own library). */
function lender(item) {
  return item.kind === store.LENT_KIND ? item.from || null : null;
}

/**
 * The content keys (base64url) of `items` (shelf items of account `account`) whose
 * book is in the catalog this device keeps of the library it came from: the account's
 * own, or for a shared copy the one that shares it, while there is access to it. Each
 * is opened once per catalog generation. The Bookshelf links their "from <library>" to
 * their card in Explore.
 */
export async function inCatalog(account, items) {
  const found = new Set();
  const byLibrary = new Map();
  for (const item of items) {
    if (item.content_key && !(item.kind === store.LENT_KIND && !item.from)) {
      const library = lender(item);
      byLibrary.set(library, [...(byLibrary.get(library) || []), item]);
    }
  }
  const granted = [...byLibrary.keys()].some(Boolean)
    ? new Set((await access.granted(account)).map((v) => v.library))
    : new Set();
  for (const [library, list] of byLibrary) {
    const cat = !library || granted.has(library) ? await keptCatalog(account, library) : null;
    for (const item of cat ? list : []) {
      if (cat.get(await bookId(c.unbase64url(item.content_key)))) {
        found.add(item.content_key);
      }
    }
  }
  return found;
}

/** The catalog of `library` (null: the account's own) kept here, opened, or null. */
async function keptCatalog(account, library) {
  const index = await store.catalogGet(account, keptAs("index", library));
  if (!index) {
    return null;
  }
  const key = `${account.account}/${library || ""}`;
  let kept = keptCatalogs.get(key);
  if (!kept || kept.generation !== index.generation) {
    kept = {
      generation: index.generation,
      ready: loadWasm().then(() => localCatalog(account, library)).then((opened) => (opened ? opened.cat : null)),
    };
    keptCatalogs.set(key, kept);
  }
  return kept.ready;
}

/** The card of a shelf item of the active account in Explore, in the catalog it came from. */
export async function cardUrl(item) {
  const q = new URLSearchParams({ book: await bookId(c.unbase64url(item.content_key)) });
  const library = lender(item);
  if (library) {
    q.set("from", library);
  }
  return `${base}/showcase?${q}`;
}

/** The catalog this device keeps of `library` (the one shown), or null (none, or broken). */
async function localCatalog(account, library = other && other.library) {
  const index = await store.catalogGet(account, keptAs("index", library));
  if (!index) {
    return null;
  }
  const cat = new wasm.LibraryCatalog();
  try {
    const summary = JSON.parse(cat.setIndex(index.plain, 0));
    for (let n = 0; n < summary.chunks.length; n++) {
      const chunk = await store.catalogGet(account, keptAs(`c/${n}`, library));
      if (!chunk) {
        throw new Error(`chunk ${n} is missing`);
      }
      // Checked by its bytes when it was fetched: by its hash now.
      cat.setKeptChunk(n, chunk.plain, chunk.hash);
    }
    return { cat, generation: index.generation, entries: summary.entries, key: null, keptAt: Number(index.kept_at) || null, window: summary.window || null };
  } catch (e) {
    console.error(e);
    cat.free();
    return null;
  }
}

/**
 * The hub's catalog of account `account`, newer than generation `lowest` (or as new):
 * `{ catalog }`, `{ none }` (the library never sent one, or the hub keeps none),
 * `{ older }` (refused: older than the one kept here), `{ changing }` (a chunk does
 * not match its index: the library is uploading) or `{ message }`.
 */
async function hubCatalog(account, lowest) {
  const fetchBlob = (path, headers) =>
    (other ? audienceFetch(path, headers) : store.api(`catalog/${path}`, headers ? { headers } : {}, account.token));
  // The path the blob is bound to (the audience's under `a/`).
  const place = (path) => (other ? `a/${path}` : path);
  // The index kept here, sealed, with its ETag: a hub that has the same one answers
  // 304 without sending it again (Phase A).
  const kept = await store.catalogGet(account, keep("index")).catch(() => null);
  const conditional = kept && kept.sealed && kept.etag ? { "If-None-Match": kept.etag } : undefined;
  const response = await fetchBlob("index", conditional);
  if (other && response.status === 401) {
    return { removed: true };
  }
  if (response.status === 404) {
    return { none: true };
  }
  const unchanged = response.status === 304 && Boolean(conditional);
  if (!response.ok && !unchanged) {
    throw new Error(`The hub answered ${response.status}.`);
  }
  const blob = unchanged ? kept.sealed : new Uint8Array(await response.arrayBuffer());
  const etag = unchanged ? kept.etag : response.headers.get("ETag");
  let header;
  try {
    header = c.catalogHeader(blob);
  } catch (e) {
    return { message: /newer shelfgauge/.test(e.message) ? "This library's catalog needs a newer shelfgauge reader." : "The hub sent a broken catalog." };
  }
  const owner = other ? other.id : account.library;
  if (header.library !== owner) {
    return { message: "The hub sent another library's catalog." };
  }
  if (header.key_scope !== (other ? c.AUDIENCE_SCOPE : c.LIBRARY_SCOPE)) {
    return { message: "This library's catalog needs a newer shelfgauge reader." };
  }
  let sealingKey;
  if (other) {
    const generation = other.keys.find((k) => k.key_id === header.key_id);
    if (!generation) {
      return { message: `Waiting for a new key from ${other.name}: it sends it while its computer is on.` };
    }
    sealingKey = await c.aesKey(c.unbase64url(generation.key));
  } else {
    sealingKey = store.libraryKey(account, header.key_id);
    if (!sealingKey) {
      return { message: "This catalog needs a newer library key: connect to the internet and open it again." };
    }
  }
  let key;
  try {
    key = await c.catalogKeyFromHeader(header, sealingKey);
  } catch (e) {
    return { message: "The hub sent a catalog that does not open." };
  }
  const libraryId = c.unhex(owner);
  const plain = await c.openCatalogBlob(key, libraryId, place("index"), blob, c.MAX_INDEX_LEN);
  const cat = new wasm.LibraryCatalog();
  let summary;
  try {
    summary = JSON.parse(cat.setIndex(plain, lowest));
  } catch (e) {
    cat.free();
    return { older: true };
  }
  // `kept_at`: when the hub last gave it (the offline line names the day).
  const keptAt = Date.now();
  const put = [[keep("index"), { generation: summary.generation, plain, sealed: blob, etag, kept_at: keptAt, window: summary.window || null }]];
  for (let n = 0; n < summary.chunks.length; n++) {
    const hash = summary.chunks[n];
    const local = await store.catalogGet(account, keep(`c/${n}`));
    if (local && local.hash === hash) {
      try {
        cat.setKeptChunk(n, local.plain, hash);
        continue;
      } catch (e) {
        // Fetched again below.
      }
    }
    const answer = await fetchBlob(`c/${n}`);
    if (other && answer.status === 401) {
      cat.free();
      return { removed: true };
    }
    if (!answer.ok) {
      cat.free();
      return { changing: true };
    }
    const chunk = await c.openCatalogBlob(key, libraryId, place(`c/${n}`), new Uint8Array(await answer.arrayBuffer()), c.MAX_CHUNK_LEN);
    put.push([keep(`c/${n}`), { hash, plain: chunk }]);
    try {
      cat.setChunk(n, chunk);
    } catch (e) {
      cat.free();
      return { changing: true };
    }
  }
  const chunkPrefix = keep("c/");
  const drop = (await store.catalogKeys(account))
    .filter((k) => String(k).startsWith(chunkPrefix) && Number(String(k).slice(chunkPrefix.length)) >= summary.chunks.length);
  await store.catalogWrite(account, put, drop);
  return { catalog: { cat, generation: summary.generation, entries: summary.entries, key, keptAt, window: summary.window || null } };
}

/** Brings the catalog shown up to date with the hub; sets `status`. */
async function refreshCatalog() {
  try {
    // The floor is the generation kept here, even when its chunks did not load.
    const kept = await store.catalogGet(p, keep("index")).catch(() => null);
    const got = await hubCatalog(p, kept ? kept.generation : 0);
    if (got.removed) {
      // The read token is gone: the library removed the access (its message may
      // still be on the way), or the person left it on another device.
      if (shown) {
        shown.cat.free();
        shown = null;
      }
      await forgetOther(p, other.library).catch(() => {});
      status = "removed";
      return;
    }
    if (got.catalog) {
      if (shown) {
        shown.cat.free();
      }
      shown = got.catalog;
      status = "";
    } else if (got.none) {
      status = shown ? "" : "none";
    } else if (got.older) {
      status = "The hub sent an older catalog than this device has: showing the one kept here.";
    } else if (got.changing) {
      status = `${shownName()} is updating its catalog: showing the one kept here.`;
    } else {
      status = got.message;
    }
  } catch (e) {
    if (e instanceof store.Unpaired) {
      throw e;
    }
    if (!ui.unreachable(e)) {
      console.error(e);
    }
    status = other && !store.mayRead(other.hub) && navigator.onLine
      ? `This page cannot read from ${other.hub} now: this hub may not exchange with it any more. Close the app and open it again; if that does not help, ask the hub's operator.`
      : !shown ? "offline"
      : shown.keptAt ? `Offline: showing the catalog as of ${new Date(shown.keptAt).toLocaleDateString()}.`
      : "Offline: showing the catalog as of the last update.";
  }
}

/** When the library's computer last checked in (from `GET /api/account`). */
async function refreshOnline() {
  onlineAt = await libraryOnlineAt(p, onlineAt);
}

/**
 * When the library of account `account` last checked in with the hub (Unix seconds),
 * or null (it does not let its members know); `known` when the hub cannot be asked.
 */
export async function libraryOnlineAt(account, known = null) {
  try {
    const response = await store.api("account", {}, account.token);
    if (response.ok) {
      const at = (await response.json()).library_online_at;
      return Number.isFinite(at) ? at : null;
    }
  } catch (e) {
    // Offline: as known.
  }
  return known;
}

/** "3 hours ago" for a Unix time in seconds. */
function ago(seconds) {
  const s = Math.max(0, Date.now() / 1000 - seconds);
  const unit = (n, one) => `${n} ${one}${n === 1 ? "" : "s"} ago`;
  if (s < 3600) {
    return unit(Math.max(1, Math.round(s / 60)), "minute");
  }
  if (s < 86400) {
    return unit(Math.round(s / 3600), "hour");
  }
  return unit(Math.round(s / 86400), "day");
}

/** A line on the library's computer: online, last online, or nothing when unknown. */
function onlineLine() {
  if (other) {
    // Another library: only when it is usually online (S7: shown once granted).
    const when = windowText(shown ? shown.window : null);
    return when ? ui.el("p", { class: "muted hub-online" }, `${other.name} is ${when}.`) : null;
  }
  return onlineNode(ui.el, ui.libraryName(p), onlineAt, shown ? shown.window : null);
}

/** How the library shown is called. */
function shownName() {
  return other ? other.name : ui.libraryName(p);
}

/**
 * The contact window of account `account`'s library as kept with its catalog here
 * (`{ hours, always }`), or null.
 */
export async function libraryWindow(account) {
  const index = await store.catalogGet(account, "index").catch(() => null);
  return (index && index.window) || null;
}

/** "19:00" (as the person's locale writes times) for a Date. */
function clock(date) {
  return date.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

/**
 * When a library with contact window `window` (`{ hours, always }`, hours of the
 * week in UTC, 0: Monday 00:00) is usually online next, in local time from `now`:
 * "usually online 19:00–23:00" (today), "usually online tomorrow 19:00–23:00", "usually
 * online on Friday 8:00–9:00, 19:00–23:00", "usually online at any time"; null
 * without a window, or one with no hours in the week ahead.
 */
export function windowText(window, now = new Date()) {
  if (!window) {
    return null;
  }
  if (window.always) {
    return "usually online at any time";
  }
  const hours = new Set(Array.isArray(window.hours) ? window.hours : []);
  for (let offset = 0; offset < 8; offset++) {
    const day = new Date(now.getFullYear(), now.getMonth(), now.getDate() + offset);
    const ranges = [];
    for (let h = 0; h < 24; h++) {
      const at = new Date(day.getFullYear(), day.getMonth(), day.getDate(), h);
      const inWindow = hours.has(((at.getUTCDay() + 6) % 7) * 24 + at.getUTCHours());
      const last = ranges[ranges.length - 1];
      if (inWindow && last && last.end === h) {
        last.end = h + 1;
      } else if (inWindow) {
        ranges.push({ start: h, end: h + 1 });
      }
    }
    const at = (h) => new Date(day.getFullYear(), day.getMonth(), day.getDate(), h);
    const ahead = ranges.filter((r) => offset > 0 || at(r.end) > now);
    if (ahead.length) {
      const when = offset === 0 ? "" : offset === 1 ? "tomorrow " : `on ${day.toLocaleDateString("en", { weekday: "long" })} `;
      return `usually online ${when}${ahead.map((r) => `${clock(at(r.start))}–${clock(at(r.end))}`).join(", ")}`;
    }
  }
  return null;
}

/** Whether a library whose computer last checked in at `at` (or null) is online now. */
function isOnlineAt(at) {
  return at !== null && Date.now() / 1000 - at < ONLINE_WITHIN_S;
}

/**
 * What a request to library `name` waits for, from its last check-in `at`, its
 * contact window `window` (or null) and whether the library has `seen` it.
 */
export function waitingText(name, at, window = null, seen = false) {
  if (isOnlineAt(at)) {
    return seen
      ? `Asked for it. ${name} got the request and is sending the book to your shelf.`
      : `Asked for it. ${name} is online: the book comes to your shelf within a minute.`;
  }
  const parts = [at !== null ? `last online ${ago(at)}` : null, windowText(window)].filter(Boolean);
  const got = seen ? `, and ${name} got the request` : "";
  return `Asked for it${got}. Waiting for ${name} to come online${parts.length ? ` (${parts.join("; ")})` : ""}: it sends the book to your shelf when its computer is on.`;
}

/**
 * The line saying whether library `name` is online, from its last check-in `at`
 * (`libraryOnlineAt`) and its contact window `window` (or null), made with `el`; null
 * when the library does not tell.
 */
export function onlineNode(el, name, at, window = null) {
  const usually = windowText(window);
  if (at === null) {
    return usually ? el("p", { class: "muted hub-online", role: "status" }, `${name} is ${usually}.`) : null;
  }
  return isOnlineAt(at)
    ? el("p", { class: "muted hub-online", role: "status" }, el("span", { class: "hub-online-dot", "aria-hidden": "true" }), ` ${name} is online.`)
    : el("p", { class: "muted hub-online", role: "status" }, `${name} was last online ${ago(at)}${usually ? `; ${usually}` : ""}.`);
}

/** Whether a book request's value still waits for the library (`pending` or `seen`). */
export function isOpenRequest(request) {
  return Boolean(request) && (request.state === "pending" || request.state === "seen");
}

/** The person's shelf and requests, by catalog book id. */
async function readAccount() {
  shelved = new Map();
  for (const item of await store.shelf(p).catch(() => [])) {
    try {
      shelved.set(await bookId(c.unbase64url(item.content_key)), item.publication);
    } catch (e) {
      // A broken item: left out.
    }
  }
  requests = new Map((await store.records(p, "book_request").catch(() => [])).map((r) => [r.id, r.value]));
  if (other) {
    other.value = (await access.accessOf(p, other.library)) || other.value;
  }
}

// ---- Navigation ----------------------------------------------------------------

function params() {
  return new URLSearchParams(location.search);
}

/** The Showcase URL with `fields` (null values left out). */
function url(fields = {}) {
  const q = new URLSearchParams();
  if (other) {
    q.set("from", other.library);
  }
  for (const [name, value] of Object.entries(fields)) {
    if (value !== null && value !== undefined && value !== "") {
      q.set(name, value);
    }
  }
  const query = q.toString();
  return `${base}/showcase${query ? `?${query}` : ""}`;
}

/** A link within the Showcase (opened without reloading the page). */
function link(text, fields, attrs = {}) {
  return ui.el("a", Object.assign({ href: url(fields), "data-showcase": "" }, attrs), text);
}

function go(href) {
  history.pushState(null, "", href);
  render();
  window.scrollTo(0, 0);
}

// ---- Views ---------------------------------------------------------------------

/** What a book's line or card says about getting it. */
function bookState(entry) {
  const own = shelved.get(entry.id);
  if (own) {
    return { state: "shelf", publication: own };
  }
  if (other) {
    // A book of another library (V3 Phase 52): its asks are in the access record.
    const ask = access.askOf(other.value, entry.id);
    if (ask && ask.state === "sending") {
      return { state: "none", unknown: true };
    }
    if (access.isOpenAsk(ask)) {
      return { state: "pending", seen: ask.state === "seen" };
    }
    if (ask && ask.state === "refused") {
      return { state: "refused", reason: ask.reason };
    }
    return { state: "none" };
  }
  const request = requests.get(entry.id);
  if (isOpenRequest(request)) {
    return { state: "pending", seen: request.state === "seen" };
  }
  if (request && request.state === "refused") {
    return { state: "refused", reason: request.reason };
  }
  return { state: entry.publication ? "published" : "none" };
}

function refusal(reason) {
  return refusalText(shownName(), reason);
}

/** Why library `name` refused a book request, from its `reason`. */
export function refusalText(name, reason) {
  switch (reason) {
    case "closed":
      return "This book is not in Explore any more.";
    case "off":
      return `${name} does not share books now.`;
    case "not-allowed":
      return `${name} has not allowed you books yet: ask its admin.`;
    case "limit":
      return `You have had as many books from ${name} today as it gives: try again tomorrow.`;
    case "drm":
      return "This book is protected by DRM and never leaves the library.";
    case "missing":
      return `${name} no longer has this book.`;
    case "quota":
      return `${name} could not send it: its space on the hub is full.`;
    case "too-large":
      return `${name} could not send it: the book is larger than the hub takes.`;
    default:
      return `${name} could not send this book. Try again later.`;
  }
}

/** The mark of a book's `state` in the lists and on its card (`null`: none). */
function badge(state) {
  const [icon, text, cls] = {
    shelf: ["i-shelf", "on your shelf", "badge badge-own"],
    pending: ["i-wait", "asked", "badge"],
    refused: ["i-problem", "refused", "badge badge-problem"],
  }[state] || [];
  return text ? ui.el("span", { class: cls }, ui.icon(icon), text) : null;
}

function bookList(page) {
  if (!page.entries.length) {
    return [ui.el("p", { class: "empty" }, "No books.")];
  }
  const list = ui.el("ul", { class: "books" });
  for (const entry of page.entries) {
    const li = ui.el("li", {}, link(entry.title || "Untitled", { book: entry.id }));
    if (entry.author.length) {
      li.append(" ", ui.el("span", { class: "authors" }, entry.author.join(", ")));
    }
    if (entry.series.length) {
      const s = entry.series[0];
      li.append(" ", ui.el("span", { class: "series" }, s.position ? `${s.name} #${s.position}` : s.name));
    }
    const b = badge(bookState(entry).state);
    if (b) {
      li.append(" ", b);
    }
    list.append(li);
  }
  return [list];
}

function pager(fields, page, total) {
  const pages = Math.ceil(total / PAGE_SIZE);
  if (pages < 2) {
    return null;
  }
  const nav = ui.el("nav", { class: "pager", "aria-label": "Pages" });
  if (page > 1) {
    nav.append(link("‹ Prev", Object.assign({}, fields, { page: page - 1 }), { rel: "prev" }));
  }
  nav.append(ui.el("span", {}, `${page} of ${pages}`));
  if (page < pages) {
    nav.append(link("Next ›", Object.assign({}, fields, { page: page + 1 }), { rel: "next" }));
  }
  return nav;
}

/** A page of a book list of the catalog. */
function books(list, arg, fields, title) {
  const pageNumber = Math.max(1, Number(params().get("page")) || 1);
  const page = JSON.parse(shown.cat.list(list, arg, (pageNumber - 1) * PAGE_SIZE, PAGE_SIZE));
  const nodes = [];
  if (title) {
    nodes.push(ui.el("h2", {}, title), ui.el("p", { class: "muted" }, `${page.total} ${page.total === 1 ? "book" : "books"}`));
  }
  nodes.push(...bookList(page), pager(fields, pageNumber, page.total));
  return nodes;
}

function names(which, param) {
  const all = JSON.parse(shown.cat.names(which));
  if (!all.length) {
    return [ui.el("p", { class: "empty" }, "None.")];
  }
  const list = ui.el("ul", { class: "authors" });
  for (const n of all) {
    list.append(ui.el("li", {}, link(n.name, { [param]: n.key || n.code }), " ", ui.el("span", { class: "count" }, String(n.count))));
  }
  return [list];
}

function formatBytes(n) {
  if (n < 1024 * 1024) {
    return `${Math.max(1, Math.round(n / 1024))} KB`;
  }
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

/** "Download book file": the book file made here from the publication's blobs. */
function downloadButton(publication) {
  const button = ui.el("button", { type: "button" }, "Download book file");
  const note = ui.el("span", { class: "muted hub-download-status", role: "status" });
  button.addEventListener("click", async () => {
    button.disabled = true;
    note.textContent = "Making the book file…";
    try {
      const { blob, name } = await bookfile.exportPublication(p, publication);
      const href = URL.createObjectURL(blob);
      const a = ui.el("a", { href, download: name, hidden: "" });
      document.body.append(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(href), 60000);
      note.textContent = "";
    } catch (e) {
      note.textContent = e instanceof bookfile.BookFileError ? e.message
        : ui.unreachable(e) ? "Offline: the book file needs a connection (or the whole book read here once)." : "The book file could not be made.";
      if (!(e instanceof bookfile.BookFileError) && !ui.unreachable(e)) {
        console.error(e);
      }
    } finally {
      button.disabled = false;
    }
  });
  return [button, " ", note];
}

/** The buttons and notes of a book card. */
function actions(entry) {
  const { state, publication, reason, seen, unknown } = bookState(entry);
  const name = ui.libraryName(p);
  const nodes = [];
  const row = ui.el("p", { class: "actions" });
  if (state === "shelf") {
    row.classList.add("hub-shelf-actions");
    row.append(ui.el("a", { class: "button primary", href: `${base}/r/${publication}` }, "Open"));
    // A copy another library shares makes no book file.
    if (!store.isLent(publication)) {
      const [download, , note] = downloadButton(publication);
      row.append(download, badge(state), note);
    } else {
      row.append(badge(state));
    }
    nodes.push(row);
    return nodes;
  }
  if (other) {
    return otherActions(entry, state, reason, seen, unknown);
  }
  if (state === "published") {
    row.append(ui.el("a", { class: "button primary", href: `${base}/r/${entry.publication}` }, "Open"), " ");
  }
  if (state === "pending") {
    nodes.push(ui.el("p", { class: "notice hub-waiting", role: "status" }, waitingText(name, onlineAt, shown ? shown.window : null, seen)));
    return nodes;
  }
  const get = ui.el("button", { type: "button", class: state === "published" ? "" : "primary" }, state === "refused" ? "Ask again" : "Get this book");
  get.addEventListener("click", async () => {
    get.disabled = true;
    await ask(entry);
  });
  if (!(state === "refused" && reason === "closed")) {
    row.append(get);
  }
  if (state === "published") {
    row.append(" ", ...downloadButton(entry.publication));
  }
  nodes.push(row);
  if (state === "refused") {
    nodes.push(ui.el("p", { class: "notice error", role: "status" }, refusal(reason)));
  } else if (state === "published") {
    nodes.push(ui.el("p", { class: "muted" }, "Already on the hub: it opens now. Get this book puts it on your shelf too."));
  }
  return nodes;
}

/**
 * The buttons and notes of a book card of another library (V3 Phase 52); `unknown`: asked
 * for, but its hub gave no answer (V3 Phase 59).
 */
function otherActions(entry, state, reason, seen, unknown) {
  const name = other.name;
  if (state === "pending") {
    return [ui.el("p", { class: "notice hub-waiting", role: "status" }, seen
      ? `${name} got the request for this book: it comes when its computer is on.`
      : `Asked ${name} for this book: it comes when its computer is on.`)];
  }
  const nodes = [];
  const line = ui.el("p", { class: "muted", role: "status" });
  if (unknown) {
    line.textContent = `It is not known whether the request reached ${name}: its hub ${other.hub} did not answer.`;
  }
  if (!(state === "refused" && reason === "closed")) {
    const button = ui.el("button", { type: "button", class: "primary" }, state === "refused" || unknown ? "Ask again" : "Ask for this book");
    button.addEventListener("click", async () => {
      button.disabled = true;
      line.textContent = "Asking…";
      try {
        await access.askBook(p, other.value, entry);
        await readAccount();
        render();
        poll();
      } catch (e) {
        const said = e instanceof access.NotSent || e instanceof access.NotKnown || e instanceof store.NoPersonalKey;
        line.textContent = said ? e.message
          : ui.unreachable(e) ? "Offline: asking needs a connection." : "The request was not sent.";
        line.setAttribute("role", "alert");
        if (!said && !ui.unreachable(e)) {
          console.error(e);
        }
        button.disabled = false;
      }
    });
    nodes.push(ui.el("p", { class: "actions" }, button));
  }
  if (state === "refused") {
    nodes.push(ui.el("p", { class: "notice error", role: "status" }, refusal(reason)));
  }
  nodes.push(line, ui.el("p", { class: "hint" }, `If ${name} shares books, it sends a copy that stays on the hub for a few days; once on your shelf it stays readable on your devices. ${name} learns which book you asked for; ${other.hub ? "both hubs see" : "the hub sees"} only that you asked${other.hub ? `, and ${other.hub} your IP address when your device reads there` : ""}.`));
  return nodes;
}

/** The catalog's library on a book card: its name, a link to its catalog, and its short address. */
function libraryLink() {
  // Of another hub: the full address, the short one would be this hub's.
  const short = other && other.hub ? other.address : `@${other ? other.address.split("@")[0] : p.handle}`;
  // Without a name of its own the address stands for it.
  const name = other && other.name === other.address ? short : shownName();
  return name === short
    ? [link(short, {})]
    : [link(name, {}), " ", ui.el("span", { class: "muted" }, short)];
}

function bookCard(id) {
  const json = shown.cat.get(id);
  if (!json) {
    return [ui.el("p", { class: "empty" }, other ? `This book is not in ${other.name}'s catalog (any more).` : "This book is not in Explore (any more)."), ui.el("p", {}, link(other ? `Back to ${other.name}'s catalog` : "Back to Explore", {}))];
  }
  const entry = JSON.parse(json);
  const info = ui.el("div", { class: "info" }, ui.el("h1", {}, entry.title || "Untitled"));
  if (entry.author.length) {
    const by = ui.el("p", { class: "by" });
    entry.author.forEach((a, i) => {
      if (i) {
        by.append(", ");
      }
      by.append(link(a, { author: authorKey(a) }));
    });
    info.append(by);
  }
  const facts = ui.el("dl", { class: "facts" });
  const fact = (term, ...value) => facts.append(ui.el("dt", {}, term), ui.el("dd", {}, ...value));
  fact("Library", ...libraryLink());
  if (entry.series.length) {
    const nodes = [];
    entry.series.forEach((s, i) => {
      if (i) {
        nodes.push("; ");
      }
      nodes.push(link(s.position ? `${s.name} #${s.position}` : s.name, { series: authorKey(s.name) }));
    });
    fact("Series", ...nodes);
  }
  if (entry.subject.length) {
    const nodes = [];
    entry.subject.forEach((g, i) => {
      if (i) {
        nodes.push(", ");
      }
      nodes.push(link(g.name, { genre: g.code }));
    });
    fact("Genres", ...nodes);
  }
  if (entry.language) {
    fact("Language", entry.language);
  }
  fact("Format", `${entry.format || "book"}, ${formatBytes(entry.size)}`);
  if (entry.added) {
    fact("Added", new Date(entry.added * 1000).toLocaleDateString());
  }
  info.append(facts, ...actions(entry));
  const placeholder = ui.el("div", { class: "cover placeholder", "aria-hidden": "true" }, entry.title || "");
  const card = ui.el("article", { class: "book-card" }, placeholder, info);
  if (entry.cover) {
    showCover(entry, placeholder);
  }
  const nodes = [card];
  if (entry.description) {
    nodes.push(ui.el("section", { class: "annotation" }, ui.el("h2", {}, "Annotation"), ui.el("p", {}, entry.description)));
  }
  return nodes;
}

// ---- Covers --------------------------------------------------------------------

// Thumbnails asked for in this page's life (not asked again).
const coversAsked = new Set();

/**
 * The thumbnail of `entry` in place of `placeholder`: kept here, else fetched, else
 * (with `ask`) asked for, and fetched again when the library answered.
 */
async function showCover(entry, placeholder, ask = true) {
  try {
    let image = await store.catalogGet(p, keep(`t/${entry.cover}`));
    if (!image && shown.key) {
      const path = `t/${entry.cover}`;
      const response = other ? await audienceFetch(path) : await store.api(`catalog/${path}`, {}, p.token);
      if (response.ok) {
        const sealed = new Uint8Array(await response.arrayBuffer());
        const plain = await c.openCatalogBlob(shown.key, c.unhex(other ? other.id : p.library), other ? `a/${path}` : path, sealed, MAX_THUMBNAIL);
        image = new Blob([plain], { type: "image/jpeg" });
        await store.catalogWrite(p, [[keep(path), image]]);
      } else if (!other && response.status === 404 && ask && (await askCover(entry.cover))) {
        coversWaiting.set(entry.cover, [entry, placeholder]);
        poll();
      }
    }
    if (image && placeholder.isConnected) {
      const img = ui.el("img", { class: "cover", alt: `Cover of ${entry.title || "the book"}` });
      img.src = URL.createObjectURL(image);
      img.addEventListener("load", () => URL.revokeObjectURL(img.src), { once: true });
      placeholder.replaceWith(img);
    }
  } catch (e) {
    if (!ui.unreachable(e)) {
      console.error(e);
    }
  }
}

/**
 * Asks the library for a thumbnail (a `cover_request` record of this device); false
 * when it was asked for already in this page's life.
 */
async function askCover(cover) {
  if (coversAsked.has(cover)) {
    return false;
  }
  coversAsked.add(cover);
  coversAskedAt = Date.now();
  await store.write(p, "cover_request", `covers-${p.device}`, {
    covers: [...coversAsked].slice(-200),
    updated_at: Math.floor(Date.now() / 1000),
  });
  await store.push(p).catch(() => {});
  return true;
}

/**
 * Once the library answered the thumbnails asked for (it deleted the request), fetches
 * those still on the page once more.
 */
async function coversAnswered() {
  if (!coversWaiting.size) {
    return;
  }
  if (Date.now() - coversAskedAt >= COVER_WAIT_MS) {
    coversWaiting.clear();
    return;
  }
  const asked = await store.get(p, "cover_request", `covers-${p.device}`).catch(() => null);
  if (asked) {
    return;
  }
  const waiting = [...coversWaiting.values()];
  coversWaiting.clear();
  for (const [entry, placeholder] of waiting) {
    if (placeholder.isConnected) {
      showCover(entry, placeholder, false);
    }
  }
}

/** The key the lists of authors and series take (the core's `normalize_key`). */
function authorKey(name) {
  return wasm.normalizeKey(name);
}

function emptyShowcase() {
  if (other) {
    return [ui.el("p", { class: "empty" }, `${other.name} shows no books to other libraries yet.`)];
  }
  const name = ui.libraryName(p);
  const nodes = [ui.el("p", { class: "empty" }, `${name} hasn't shown any books in Explore yet.`)];
  // For everyone: the hub does not know who the library's admins are (Phase 53.4).
  nodes.push(ui.el("p", { class: "hint" },
    "Its admin chooses them on the library's computer: in Explore, open Folders in the sidebar and check Show to members next to a folder."));
  return nodes;
}

/** The page tabs, Showcase active; its tab goes to the Showcase's start in place. */
function showcaseTabs(title) {
  const nodes = ui.pageTabs("showcase", title === undefined ? {} : { title });
  const tab = nodes[nodes.length - 1].querySelector(".active");
  tab.setAttribute("href", url({}));
  tab.dataset.showcase = "";
  return nodes;
}

function heading() {
  const name = ui.libraryName(p);
  const day = shown && shown.generation
    ? new Date(shown.generation).toLocaleDateString(undefined, { day: "numeric", month: "long", year: "numeric" })
    : "";
  // Some locales end the date with a dot of their own ("1 ноября 2026 г."): no second one.
  const updated = day ? ` Updated ${day}${day.endsWith(".") ? "" : "."}` : "";
  const nodes = [...showcaseTabs()];
  if (switchNode) {
    nodes.push(switchNode);
  }
  // Find a library: the way to other libraries' catalogs, which open here (in the
  // switch once one granted access).
  const find = ui.el("a", { class: "hub-find-tab", href: `${base}/to`, title: "Look a library up by its address" }, "+ Find a library");
  if (switchNode) {
    switchNode.querySelector(".hub-find-tab")?.remove();
    switchNode.append(find);
  } else {
    nodes.push(ui.el("p", { class: "muted hub-find-link" }, find, " by its address"));
  }
  if (other) {
    nodes.push(ui.el("p", { class: "muted" }, `The books ${other.name} `, ui.el("span", { class: "muted" }, `<${other.address}>`), ` shows to other libraries.${updated}`));
    const fresh = newSince();
    if (fresh) {
      nodes.push(ui.el("p", { class: "hub-new-since" }, link(fresh.text, { view: "new" })));
    }
  } else {
    nodes.push(ui.el("p", { class: "muted" }, `The books of ${name}: get any of them onto your shelf.${updated}`));
  }
  const online = onlineLine();
  if (online) {
    nodes.push(online);
  }
  if (status && status !== "none" && status !== "offline" && status !== "removed") {
    nodes.push(ui.el("p", { class: "muted hub-sync", role: "status" }, status));
  }
  return nodes;
}

// The switch between the home library and the libraries this account has access to
// (null: none granted), made when the page opens.
let switchNode = null;

/** The switch for the granted libraries `grants` (their `access` records). */
function librarySwitch(grants) {
  if (!grants.length) {
    return null;
  }
  const nav = ui.el("nav", { class: "hub-showcase-tabs hub-library-switch", "aria-label": "Libraries" });
  const home = ui.el("a", { href: `${base}/showcase` }, ui.libraryName(p));
  if (!other) {
    home.className = "active";
    home.setAttribute("aria-current", "page");
  }
  nav.append(home);
  for (const value of grants) {
    const a = ui.el("a", { href: access.otherCatalogUrl(value), title: value.address }, value.name || value.address);
    if (other && other.library === value.library) {
      a.className = "active";
      a.setAttribute("aria-current", "page");
    }
    nav.append(a);
  }
  return nav;
}

/** The books added since the last visit on this device (at most 200), or null. */
function newBooks() {
  if (!other || !other.since || !shown || !shown.entries) {
    return null;
  }
  const since = other.since / 1000;
  const page = JSON.parse(shown.cat.list("recent", "", 0, 200));
  return page.entries.filter((e) => Number(e.added) > since);
}

/** "3 new since 3 Dec 2026", or null. */
function newSince() {
  const fresh = newBooks();
  if (!fresh || !fresh.length) {
    return null;
  }
  const date = new Date(other.since).toLocaleDateString("en-GB", { day: "numeric", month: "short", year: "numeric" });
  const count = fresh.length >= 200 ? "200+" : String(fresh.length);
  return { text: `${count} new since your last visit on ${date}` };
}

function searchForm(query) {
  const input = ui.el("input", { type: "search", name: "q", placeholder: "Title, author, series, genre", "aria-label": "Search the catalog", autocomplete: "off" });
  input.value = query;
  const form = ui.el("form", { class: "inline-form hub-showcase-search", role: "search" }, input, ui.el("button", { type: "submit" }, "Search"));
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    go(url({ q: input.value.trim() }));
  });
  return form;
}

function tabs(current) {
  const nav = ui.el("nav", { class: "hub-showcase-tabs", "aria-label": "Explore" });
  for (const [view, text] of [["recent", "Recent"], ["authors", "Authors"], ["series", "Series"], ["genres", "Genres"], ["all", "All books"]]) {
    const a = link(text, view === "recent" ? {} : { view });
    if (view === current) {
      a.setAttribute("aria-current", "page");
      a.className = "active";
    }
    nav.append(a);
  }
  return nav;
}

/** Renders the Showcase for the current URL. */
function render() {
  const q = params();
  if (!shown) {
    const nodes = heading();
    if (status === "removed") {
      nodes.push(ui.el("p", { class: "empty" }, `Your access to ${other.name}'s catalog has ended.`));
    } else if (status === "none") {
      nodes.push(ui.el("p", { class: "empty" }, `${shownName()} has not sent its catalog to the hub yet. It does when its computer is on.`));
    } else if (status === "offline") {
      nodes.push(ui.el("p", { class: "empty" }, "Offline: Explore opens once this device has downloaded the catalog with a connection."));
    } else if (status) {
      nodes.push(ui.el("p", { class: "error" }, status));
    }
    ui.show(...nodes);
    return;
  }
  if (q.has("book")) {
    // The card has its own title (the book's); the tabs above it lead back to the
    // Bookshelf and to Explore (the system's back to where it was opened).
    ui.show(...showcaseTabs(null), ...bookCard(q.get("book")));
    return;
  }
  const nodes = heading();
  if (!shown.entries) {
    nodes.push(...emptyShowcase());
    ui.show(...nodes);
    return;
  }
  const query = q.get("q") || "";
  nodes.push(searchForm(query));
  if (query) {
    nodes.push(...books("search", query, { q: query }, `Found for “${query}”`));
  } else if (q.has("author")) {
    nodes.push(tabs("authors"), ...books("author", q.get("author"), { author: q.get("author") }, authorTitle("authors", q.get("author"))));
  } else if (q.has("series")) {
    nodes.push(tabs("series"), ...books("series", q.get("series"), { series: q.get("series") }, authorTitle("series", q.get("series"))));
  } else if (q.has("genre")) {
    nodes.push(tabs("genres"), ...books("genre", q.get("genre"), { genre: q.get("genre") }, genreTitle(q.get("genre"))));
  } else {
    const view = q.get("view") || "recent";
    nodes.push(tabs(view));
    if (view === "authors" || view === "series") {
      nodes.push(...names(view, view === "authors" ? "author" : "series"));
    } else if (view === "genres") {
      nodes.push(...names("genres", "genre"));
    } else if (view === "all") {
      nodes.push(...books("all", "", { view: "all" }, null));
    } else if (view === "new" && other) {
      const fresh = newBooks() || [];
      nodes.push(ui.el("h2", {}, "New since your last visit"), ...bookList({ entries: fresh }));
    } else {
      nodes.push(...books("recent", "", {}, null));
    }
  }
  ui.show(...nodes.filter(Boolean));
}

function authorTitle(which, key) {
  const found = JSON.parse(shown.cat.names(which)).find((n) => n.key === key);
  return found ? found.name : key;
}

function genreTitle(code) {
  const found = JSON.parse(shown.cat.names("genres")).find((n) => n.code === code);
  return found ? found.name : code;
}

// ---- Requests ------------------------------------------------------------------

/** "Get this book": a request record, pushed at once; the answer comes by polling. */
async function ask(entry) {
  const value = await requestBook(p, entry.id);
  requests.set(entry.id, value);
  render();
  try {
    await store.push(p);
  } catch (e) {
    if (!ui.unreachable(e)) {
      console.error(e);
    }
  }
  poll();
}

/**
 * Writes a pending request of account `account` for catalog book `id` (hex) and
 * leaves it for the next push; the request's value. Later than an earlier answer kept
 * here, so it wins the merge even when the library's clock is ahead of this device's.
 */
export async function requestBook(account, id) {
  const earlier = await store.get(account, "book_request", id).catch(() => null);
  const now = Math.floor(Date.now() / 1000);
  const updatedAt = earlier && Number.isInteger(earlier.updated_at) ? Math.max(now, earlier.updated_at + 1) : now;
  const value = { book: id, reason: null, state: "pending", updated_at: updatedAt };
  await store.write(account, "book_request", id, value);
  return value;
}

/** Whether a book or thumbnails asked for wait for the library's answer. */
function waitingForAnswers() {
  const books = other
    ? (other.value && Array.isArray(other.value.asks) ? other.value.asks : []).some((a) => access.isOpenAsk(a) && !shelved.has(a.book))
    : [...requests.entries()].some(([id, r]) => isOpenRequest(r) && !shelved.has(id));
  const covers = coversWaiting.size > 0 && Date.now() - coversAskedAt < COVER_WAIT_MS;
  return books || covers;
}

/**
 * While a request waits and the page is visible, holds a pull open (the hub answers
 * as soon as the account changes, Phase 31.7); on a change, syncs and draws the page
 * again. A hub that answers at once, or one out of reach, is asked again after
 * POLL_MS. A hidden page lets go of the held call ([`watchVisibility`]).
 */
function poll() {
  clearTimeout(pollTimer);
  if (pollAbort || document.hidden || store.replaced() || !waitingForAnswers()) {
    return;
  }
  const controller = new AbortController();
  pollAbort = controller;
  (async () => {
    let next = 0;
    try {
      const outcome = await store.awaitChange(p, controller.signal);
      if (outcome === "changed") {
        p = await ui.syncAccount(p);
        await readAccount();
        await refreshOnline();
        render();
        await coversAnswered();
      } else if (outcome === "quick") {
        next = POLL_MS;
      }
    } catch (e) {
      if (!controller.signal.aborted && !ui.unreachable(e)) {
        console.error(e);
      }
      next = POLL_MS;
    } finally {
      pollAbort = null;
    }
    if (!controller.signal.aborted) {
      pollTimer = setTimeout(poll, next);
    }
  })();
}

/** Lets go of the held call while the page is hidden, and looks again when shown. */
function watchVisibility() {
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      clearTimeout(pollTimer);
      if (pollAbort) {
        pollAbort.abort();
      }
    } else {
      poll();
    }
  });
}

/**
 * The Showcase page; `helpers` are the shelf page's (`el`, `icon`, `show`, `notice`,
 * `syncAccount`, `libraryName`, `unreachable`, `signedOut`, `dropAccount`).
 */
export async function showcasePage(helpers) {
  ui = helpers;
  p = await store.current();
  if (!p) {
    ui.show(...ui.signedOut());
    return;
  }
  ui.show(...showcaseTabs(), ui.el("p", { class: "muted", role: "status" }, "Opening…"));
  await loadWasm();
  await access.absorb(p).catch(() => 0);
  const grants = await access.granted(p).catch(() => []);
  const from = params().get("from");
  if (from) {
    const value = grants.find((v) => v.library === from);
    if (!value) {
      const kept = await access.accessOf(p, from);
      const name = (kept && (kept.name || kept.address)) || "This library";
      ui.show(...showcaseTabs(), ui.el("p", { class: "empty" }, kept && access.stateOf(kept) === "removed"
        ? `${name} removed your access to its catalog.`
        : `You have no access to ${name === "This library" ? "this library" : name}'s catalog.`));
      return;
    }
    // The last visit, kept on this device only (with the catalog, never pushed).
    const visit = `x/${from}/visit`;
    const since = Number(await store.catalogGet(p, visit).catch(() => 0)) || 0;
    await store.catalogWrite(p, [[visit, Date.now()]]).catch(() => {});
    other = {
      library: from,
      name: value.name || value.address,
      address: value.address,
      readToken: value.grant.read_token,
      keys: value.grant.audience || [],
      since,
      value,
      hub: value.hub || null,
      id: value.hub_library || value.library,
    };
    if (other.hub) {
      // This page may have been opened before its hub was one to read from.
      await store.ensureReads(p, other.hub);
    }
  }
  switchNode = librarySwitch(grants);
  shown = await localCatalog(p);
  await readAccount();
  render();
  try {
    p = await ui.syncAccount(p);
  } catch (e) {
    if (e instanceof store.Unpaired) {
      await ui.dropAccount(p);
      return;
    }
  }
  await refreshCatalog();
  await readAccount();
  await refreshOnline();
  render();
  poll();
  watchVisibility();
  window.addEventListener("popstate", render);
  document.getElementById("hub-app").addEventListener("click", (event) => {
    const a = event.target.closest("a[data-showcase]");
    if (a && !event.ctrlKey && !event.metaKey && !event.shiftKey && event.button === 0) {
      event.preventDefault();
      go(a.getAttribute("href"));
    }
  });
}
