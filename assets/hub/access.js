// Asking another library for its catalog (V3 Phase 50). A request goes into that
// library's mailbox on the hub, sealed to the library's key (the WASM binding
// `sealAccessRequest`, shelfgauge_core::access); the hub stamps the sender from this
// device's token. The library answers through the reply token given with the
// request: an `inbox` record of the account, sealed to the request's one-time key
// (the answer) or under the grant key (later messages, such as `removed`).
//
// Everything about it is a personal record `access` per library (under the personal
// key: the home library reads none of it, S1): the one-time key's seed until the
// answer, the reply token, the grant. It is written before the request is sent, so a
// resend uses the same record id (the hub writes it once).
//
// Once granted, the grant holds the library's audience key generations (V3 Phase 51),
// and later `audience_key` messages add new ones; with the grant's read token they
// open the library's catalog for other libraries in Explore (showcase.js).
//
// With access, the person may ask for a book of that catalog (V3 Phase 52, when the
// library shares books): a `book_request` into its mailbox (the WASM binding
// `sealBookRequest`, sealed to its current keys, looked up again), noted in the
// record's `asks`. The library answers under the grant key, one inbox record per
// request: a `receipt` (`seen`, or `refused` with a reason), then a `lent_book` with
// the shared copy's publication and its book key, which goes on the shelf as a
// `shelf_item` of kind `lent` (`from`: the library). Those are matched by request
// id, not by the message counter: they may come in any order.
//
// A library of another hub (V3 Phase 59): the record has `hub` and `hub_library` (its id
// there), `library` is its network id (elsewhere.js), and so is what is sealed to it.
// Requests go through this hub, which passes them on; the catalog and the books are read
// from the other hub directly (store.js `readShared`). When that hub gives no answer, the
// request may have arrived all the same: it stays `sending`, and is sent again as it is.
//
// Text from the hub and from libraries goes in as text only.
import * as account from "./account.js";
import * as c from "./crypto.js";
import * as elsewhere from "./elsewhere.js";
import * as lookup from "./lookup.js";
import { forgetOther, windowText } from "./showcase.js";
import * as store from "./store.js";

// The most audience key generations kept per library (the core's MAX_AUDIENCE_KEYS).
const MAX_AUDIENCE_KEYS = 4;

const KIND = "access";

// The most book requests kept per library (the oldest finished ones go first).
const MAX_ASKS = 50;
const DAY_S = 86400;

/** A date in words, in English as the rest of the app ("3 Dec 2026"). */
const DAY = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short", year: "numeric" });

function day(seconds) {
  return DAY.format(new Date(seconds * 1000));
}

function nowS() {
  return Math.floor(Date.now() / 1000);
}

function random(n) {
  return crypto.getRandomValues(new Uint8Array(n));
}

/** The `access` record of `library` kept by account `p`, or null. */
export function accessOf(p, library) {
  return store.get(p, KIND, library).catch(() => null);
}

/** Every `access` record of account `p`, by address. */
export async function all(p) {
  const list = await store.records(p, KIND).catch(() => []);
  return list.map((r) => r.value).sort((a, b) => String(a.address).localeCompare(String(b.address)));
}

/** Keeps `value` and pushes it (to the person's other devices). */
async function keep(p, value) {
  // Always newer than the version before it, also within one second: between equal
  // times the bytes decide (store.js `newer`), and a request sent could be "sending" again.
  value.updated_at = Math.max(nowS(), Number(value.updated_at || 0) + 1);
  await store.write(p, KIND, value.library, value);
  store.push(p).catch(() => {});
}

// How long a request that another hub gave no answer to can be sent again: as long as a
// hub keeps one by default.
const SENDING_S = 30 * 86400;

/**
 * Whether the request of `value` is still open in the record kept now: a sync, also in
 * another tab, may have taken the answer, or the person cancelled it, meanwhile.
 */
async function stillOpen(p, value) {
  const kept = await accessOf(p, value.library);
  return Boolean(kept) && kept.request_id === value.request_id && ["sending", "sent"].includes(kept.state);
}

async function forget(p, library) {
  await store.remove(p, KIND, library);
  store.push(p).catch(() => {});
  await forgetOther(p, library).catch(() => {});
}

/**
 * The state of `value` at `now`, for the page: `sending`, `sent`, `expired`,
 * `granted`, `declined`, `removed`.
 */
export function stateOf(value, now = nowS()) {
  if (value.state === "sent" && value.expires_at && value.expires_at <= now) {
    return "expired";
  }
  // Never answered by another hub, which may be gone for good.
  if (value.state === "sending" && value.hub && Number(value.sent_at) + SENDING_S <= now) {
    return "expired";
  }
  return value.state;
}

/** What the hub's refusal of a request to `name` (of `hub`) says to the person. */
function refusal(status, code, name, hub) {
  const said = elsewhere.refusal(code, hub);
  if (said) {
    return said;
  }
  switch (code) {
    case "closed":
      return `${name} takes no requests now.`;
    case "blocked":
      return `${name} does not take requests from you.`;
    case "request_open":
      return `You have asked ${name} already: wait for the answer, or cancel the request first.`;
    case "stale_keys":
      return `${name} changed its keys just now: look it up again and ask once more.`;
    case "probation":
      return "Your library is new on this hub: for now its people cannot ask other libraries.";
    case "own_library":
      return "This is your own library: you read its catalog already.";
    case "rate_limited":
      return "You have asked many libraries today: try again tomorrow.";
    case "mailbox_full":
      return `${name} has too many requests waiting: try again later.`;
    case "mail_paused":
      return "The hub's operator has paused requests between libraries for a while: try again later.";
    default:
      return `The hub refused the request (${status}${code ? `, ${code}` : ""}).`;
  }
}

/** Thrown when a request is not sent; `message` is for the person. */
export class NotSent extends Error {}

/**
 * Thrown when the library's hub gave no answer: the request may have arrived. It is kept
 * as it is and may be sent again; `message` is for the person.
 */
export class NotKnown extends Error {}

/** Throws what the hub's refusal `response` of a request to the library of `value` is. */
async function refused(response, value, words) {
  const answer = await response.json().catch(() => ({}));
  const message = words(response.status, answer.error, value.name || value.address, value.hub);
  throw answer.error === "peer_unreachable" ? new NotKnown(message) : new NotSent(message);
}

/** The library of `value` as the hub's calls name it. */
function recipient(value) {
  return value.hub ? { library: value.hub_library, hub: value.hub } : { library: value.library };
}

/**
 * Sends (or sends again) the request kept in `value` to the library whose keys
 * (`{ seal, generation }`, from the lookup the person accepted) are `keys`, with the
 * name and message the person gave. Keeps the record's expiry; throws NotSent with
 * the hub's refusal (a refused first request is forgotten again), NotKnown without an
 * answer of the library's hub.
 */
async function send(p, value, keys, who, message) {
  const wasm = await account.wasm();
  const seed = c.unbase64url(value.one_time_seed);
  const me = await elsewhere.me(p, value.hub);
  let sealed;
  try {
    sealed = wasm.sealAccessRequest(c.unbase64url(keys.seal), keys.generation, value.library, me.id,
      value.request_id, wasm.publicKey("seal", seed), value.reply_token, who, message, random(32), me.between);
  } catch (e) {
    const what = e && e.message;
    throw new NotSent(what === "name" ? "Give a name of at most 64 characters." : what === "message" ? "The message is too long." : "The request could not be sealed.");
  }
  const body = Object.assign(recipient(value), {
    kind: "access_request", id: value.request_id,
    data: c.base64url(sealed), reply: c.base64url(wasm.tokenHash(value.reply_token)),
  });
  const response = await store.api("mailbox", store.json("POST", body), p.token);
  if (!response.ok) {
    await refused(response, value, refusal);
  }
  const answer = await response.json();
  if (!await stillOpen(p, value)) {
    return;
  }
  value.state = "sent";
  value.expires_at = Number(answer.expires_at) || null;
  delete value.who;
  delete value.message;
  await keep(p, value);
}

/**
 * Asks `library` (`{ library, hub, hub_library, address, name }`, its keys `keys`) for its catalog as
 * account `p`, with `who` (the name sent) and an optional `message`. Throws
 * store.NoPersonalKey on a device without the personal key, NotSent with the hub's
 * refusal, store.Unreachable offline (the request then waits on this device and is
 * sent from the library's page).
 */
export async function ask(p, library, keys, who, message) {
  if (!store.hasPersonal(p)) {
    throw new store.NoPersonalKey("This device does not hold your personal key: ask from one of your other devices.");
  }
  const value = {
    library: library.library,
    address: library.address,
    name: library.name || "",
    state: "sending",
    request_id: c.base64url(random(16)),
    one_time_seed: c.base64url(random(32)),
    reply_token: c.base64url(random(32)),
    sent_at: nowS(),
    expires_at: null,
    n: 0,
    // Kept until sent, for Send it now after an offline first try.
    who,
    message,
  };
  if (library.hub) {
    value.hub = library.hub;
    value.hub_library = library.hub_library;
  }
  await keep(p, value);
  try {
    await send(p, value, keys, who, message);
  } catch (e) {
    if (e instanceof NotSent && await stillOpen(p, value)) {
      await forget(p, value.library);
    }
    throw e;
  }
}

/** Sends again a request kept as `sending` (it was not answered by the hub). */
export function resend(p, value, keys, who, message) {
  return send(p, value, keys, who, message);
}

/**
 * Cancels the open request of `value`: the hub drops it and the reply token given
 * with it; this device forgets it. A request to another hub that did not answer is kept
 * here, to be cancelled again: it may still lie there, and no new one is taken beside it.
 */
export async function cancel(p, value) {
  const response = await store.api("mailbox/withdraw", store.json("POST", await withdrawal(value)), p.token);
  if (!response.ok && response.status !== 404) {
    const { error } = await response.json().catch(() => ({}));
    if (!value.hub || !elsewhere.isLasting(error)) {
      throw new Error(elsewhere.refusal(error, value.hub) || `The hub did not cancel the request (${response.status}).`);
    }
    // Nothing goes to that hub any more: the token at least ends here.
    const hash = c.base64url((await account.wasm()).tokenHash(value.reply_token));
    await store.api("tokens/revoke", store.json("POST", { hash }), p.token);
  }
  await forget(p, value.library);
}

/** The body that withdraws the request of `value`. */
async function withdrawal(value) {
  const body = Object.assign(recipient(value), { id: value.request_id });
  if (value.hub) {
    body.reply = c.base64url((await account.wasm()).tokenHash(value.reply_token));
  }
  return body;
}

/**
 * Gives up the access of `value`: the reply token is revoked on the hub (the library
 * learns it when it next writes), this device forgets the grant.
 */
export async function leave(p, value) {
  const wasm = await account.wasm();
  const hash = c.base64url(wasm.tokenHash(value.reply_token));
  const response = await store.api("tokens/revoke", store.json("POST", { hash }), p.token);
  if (!response.ok && response.status !== 404) {
    throw new Error(`The hub did not end the access (${response.status}).`);
  }
  await forget(p, value.library);
}

/** What the hub's refusal of a book request says to the person. */
function bookRefusal(status, code, name, hub) {
  const said = elsewhere.refusal(code, hub);
  if (said) {
    return said;
  }
  switch (code) {
    case "sharing_off":
      return "This hub does not share books between libraries.";
    case "book_limit":
      return `You have asked ${name} for many books today: try again tomorrow.`;
    case "request_open":
      return `You have asked ${name} for many books it has not answered yet: wait for them first.`;
    case "mail_paused":
      return "The hub's operator has paused requests between libraries for a while: try again later.";
    case "mailbox_full":
      return `${name} has too many requests waiting: try again later.`;
    default:
      return `The hub refused the request (${status}${code ? `, ${code}` : ""}).`;
  }
}

/** The newest ask of `value` for book `book` (its catalog id), or null. */
export function askOf(value, book) {
  const asks = (value && Array.isArray(value.asks) ? value.asks : []).filter((a) => a.book === book);
  return asks.sort((a, b) => Number(b.at || 0) - Number(a.at || 0))[0] || null;
}

/** Whether `ask` still waits for the library (sent, or seen and not answered). */
export function isOpenAsk(ask) {
  return Boolean(ask) && (ask.state === "sent" || ask.state === "seen" || ask.state === "sending");
}

/** Keeps `ask` in `value.asks`, the newest MAX_ASKS (open ones first). */
function putAsk(value, ask) {
  const asks = (Array.isArray(value.asks) ? value.asks : []).filter((a) => a.request_id !== ask.request_id);
  asks.push(ask);
  asks.sort((a, b) => Number(isOpenAsk(b)) - Number(isOpenAsk(a)) || Number(b.at || 0) - Number(a.at || 0));
  value.asks = asks.slice(0, MAX_ASKS);
}

/**
 * Asks the library of `value` (a granted `access` record) for book `entry` of its
 * catalog as account `p`. Throws store.NoPersonalKey on a device without the personal
 * key, NotSent with the hub's refusal or keys not taken, store.Unreachable offline,
 * NotKnown without an answer of the library's hub (asked again, it is the same request).
 */
export async function askBook(p, value, entry) {
  if (!store.hasPersonal(p)) {
    throw new store.NoPersonalKey("This device does not hold your personal key: ask from one of your other devices.");
  }
  let keys;
  try {
    keys = await lookup.currentKeys(p, value.address);
  } catch (e) {
    if (e instanceof lookup.KeysNotTaken) {
      throw new NotSent(e.message);
    }
    throw e;
  }
  const wasm = await account.wasm();
  const open = askOf(value, entry.id);
  const ask = open && open.state === "sending" ? open : {
    request_id: c.base64url(random(16)),
    book: entry.id,
    title: String(entry.title || ""),
    state: "sending",
    at: nowS(),
  };
  const me = await elsewhere.me(p, value.hub);
  const sealed = wasm.sealBookRequest(c.unbase64url(keys.seal), keys.generation, value.library, me.id,
    ask.request_id, ask.book, ask.at, random(32), me.between);
  const body = Object.assign(recipient(value), { kind: "book_request", id: ask.request_id, data: c.base64url(sealed) });
  const response = await store.api("mailbox", store.json("POST", body), p.token);
  let failure = null;
  let unknown = false;
  if (response.ok) {
    const answer = await response.json().catch(() => ({}));
    ask.state = "sent";
    ask.expires_at = Number(answer.expires_at) || null;
  } else {
    const { error } = await response.clone().json().catch(() => ({}));
    failure = await refused(response, value, bookRefusal).catch((e) => e);
    // What this hub itself refused says nothing about an earlier try.
    unknown = failure instanceof NotKnown || (ask === open && elsewhere.saysNothing(error));
  }
  if (failure && !unknown && ask !== open) {
    throw failure;
  }
  // Read again: a sync may have taken a message (a new audience key) meanwhile.
  const fresh = (await accessOf(p, value.library)) || value;
  const now = askOf(fresh, ask.book);
  if (now && now.request_id === ask.request_id && now.state !== "sending") {
    return now; // Answered while it was sent again.
  }
  if (failure && !unknown) {
    // It did not arrive before either: the next one is a new request.
    fresh.asks = (fresh.asks || []).filter((a) => a.request_id !== ask.request_id);
  } else {
    putAsk(fresh, ask);
  }
  await keep(p, fresh);
  if (failure) {
    throw failure;
  }
  return ask;
}

/**
 * Takes message `message` (a `receipt` or `lent_book`) of the library of `value` into
 * the ask it answers; a shared book goes on account `p`'s shelf (unless the book is
 * there from the person's own library).
 */
async function takeBookMessage(p, value, message) {
  const ask = (Array.isArray(value.asks) ? value.asks : []).find((a) => a.request_id === message.request)
    || { request_id: message.request, book: message.book, title: "", at: Number(message.at) || nowS() };
  if (message.kind === "receipt") {
    if (ask.state === "lent" || ask.state === "refused") {
      return; // Answered already.
    }
    ask.state = message.state === "refused" ? "refused" : "seen";
    if (message.reason) {
      ask.reason = message.reason;
    }
  } else {
    ask.state = "lent";
    ask.publication = message.publication;
    ask.expires_at = Number(message.expires_at) || null;
    delete ask.reason;
    const id = c.contentId(c.unbase64url(message.content_key));
    const own = await store.get(p, "shelf_item", id).catch(() => null);
    if (!own || own.kind === store.LENT_KIND) {
      await store.write(p, "shelf_item", id, Object.assign({
        authors: String(message.authors || ""),
        book_key: message.book_key,
        content_key: message.content_key,
        expires_at: Number(message.expires_at) || null,
        format_version: Number(message.format_version),
        from: value.library,
        from_name: value.name || value.address,
        instance: null,
        kind: store.LENT_KIND,
        publication: message.publication,
        title: String(message.title || ""),
        updated_at: nowS(),
      }, value.hub ? { hub: value.hub } : {}));
    }
  }
  putAsk(value, ask);
  await keep(p, value);
}

/** Forgets an ended request (declined, expired, removed). */
export function dismiss(p, value) {
  return forget(p, value.library);
}

/**
 * Takes the libraries' answers and messages out of account `p`'s `inbox` records into
 * its `access` records, and deletes the records taken. A record that opens with no
 * key held here (a letter of a later shelfgauge, or an answer whose request has not
 * reached this device yet), and a message of a kind this build does not know, are
 * left as they are. Returns the number taken.
 */
export async function absorb(p) {
  if (!store.hasPersonal(p)) {
    return 0;
  }
  const inbox = await store.inbox(p);
  if (!inbox.length) {
    return 0;
  }
  const wasm = await account.wasm();
  const values = await all(p);
  // How this account is named to each library: by its hub.
  const names = new Map();
  for (const { hub } of values) {
    const known = names.has(hub || null);
    const me = known ? null : await elsewhere.me(p, hub).catch(() => null);
    if (!known) {
      names.set(hub || null, me);
    }
  }
  let taken = 0;
  for (const record of inbox) {
    const form = wasm.accessForm(record.data);
    let used = false;
    for (const value of values) {
      const me = names.get(value.hub || null);
      if (!me) {
        continue; // Offline: the next sync.
      }
      if (form === "answer" && (value.state === "sending" || value.state === "sent") && value.one_time_seed) {
        let answer;
        try {
          answer = JSON.parse(wasm.openAccessAnswer(c.unbase64url(value.one_time_seed), value.library, me.id, value.request_id, record.data, me.between));
        } catch (e) {
          continue;
        }
        delete value.one_time_seed;
        value.answered_at = Number(answer.at) || nowS();
        if (answer.answer === "granted" && answer.grant) {
          value.state = "granted";
          value.grant = answer.grant;
        } else {
          value.state = "declined";
          delete value.reply_token;
        }
        await keep(p, value);
        used = true;
        break;
      }
      if (form === "message" && value.state === "granted" && value.grant) {
        let message;
        try {
          message = JSON.parse(wasm.openAccessMessage(c.unbase64url(value.grant.grant_key), value.library, me.id, record.data, me.between));
        } catch (e) {
          continue;
        }
        if (message.kind === "receipt" || message.kind === "lent_book") {
          // Matched by request, whatever its number (the counter stays as it is).
          await takeBookMessage(p, value, message);
          used = true;
          break;
        }
        if (Number(message.n) <= Number(value.n || 0)) {
          used = true; // Played back again: changes nothing.
          break;
        }
        if (message.kind === "removed") {
          value.state = "removed";
          value.n = Number(message.n);
          value.removed_at = Number(message.at) || nowS();
          delete value.grant;
          delete value.reply_token;
          await keep(p, value);
          await forgetOther(p, value.library).catch(() => {});
          used = true;
        } else if (message.kind === "audience_key" && Number.isInteger(message.key_id) && typeof message.key === "string") {
          // A new generation of the library's audience key (checked by the WASM module).
          value.n = Number(message.n);
          const keys = (value.grant.audience || []).filter((k) => k.key_id !== message.key_id);
          keys.push({ key_id: message.key_id, key: message.key });
          keys.sort((a, b) => a.key_id - b.key_id);
          value.grant.audience = keys.slice(-MAX_AUDIENCE_KEYS);
          await keep(p, value);
          used = true;
        }
        // A kind of a later shelfgauge: kept for it.
        break;
      }
    }
    if (used) {
      await store.remove(p, store.INBOX_KIND, record.id);
      taken += 1;
    }
  }
  if (taken) {
    store.push(p).catch(() => {});
    // A grant of a library of another hub: the next page may read there.
    await store.refreshReads(p).catch(() => {});
  }
  return taken;
}

/** Explore with the catalog of the library of `value`. */
export function otherCatalogUrl(value) {
  return `${store.base}/showcase?${new URLSearchParams({ from: value.library })}`;
}

/** The libraries account `p` has access to (their `access` records). */
export async function granted(p) {
  return (await all(p)).filter((v) => stateOf(v) === "granted" && v.grant);
}

/** The words for a request's state, for `value` (`name` is how the library is called). */
export function stateText(value, name) {
  switch (stateOf(value)) {
    case "sending":
      return value.hub
        ? `It is not known whether the request arrived: this device was offline, or the hub ${value.hub} did not answer. Send it again.`
        : "Not sent yet: this device was offline.";
    case "sent":
      return `Request sent, waiting for ${name}${value.expires_at ? ` · expires ${day(value.expires_at)}` : ""}.`;
    case "expired":
      return `No answer from ${name} in ${Math.round(((value.expires_at || 0) - (value.sent_at || 0)) / DAY_S) || 30} days: the request expired.`;
    case "granted":
      return `You have access to ${name}'s catalog${value.answered_at ? ` since ${day(value.answered_at)}` : ""}.`;
    case "declined":
      return `${name} declined your request.`;
    case "removed":
      return `${name} removed your access.`;
    default:
      return "";
  }
}

/** A button with `text` that runs `fn`, telling failures in `line`. */
function button(ui, text, fn, line, cls) {
  const b = ui.el("button", { type: "button", class: cls || "" }, text);
  b.addEventListener("click", async () => {
    b.disabled = true;
    try {
      await fn();
    } catch (e) {
      line.textContent = e && e.message ? e.message : "That did not work.";
      line.setAttribute("role", "alert");
    } finally {
      b.disabled = false;
    }
  });
  return b;
}

/** Who sees what of a request of account `p` to `library`, called `name`, and of its catalog. */
function privacyText(p, library, name) {
  const sent = `${name} sees your address ${p.name}.${p.handle}@${account.hubName()} and what you write here.`;
  const end = "Without an answer the request expires after a while.";
  if (library.hub) {
    return `${sent} Your hub and the hub of ${name}, ${library.hub}, see that you asked ${name} and when, not what you wrote. Once you have access, your device reads the catalog and the books from ${library.hub} directly: that hub sees your IP address and when you read, not what is in them. ${end}`;
  }
  return `${sent} The hub sees that you asked ${name} and when, not what you wrote. Once you have access, the hub also sees when your device fetches parts of its catalog, not what is in them. ${end}`;
}

/**
 * The part of a library's page (`/to#…`) about its catalog, for account `p`:
 * `library` `{ library, hub, hub_library, address, name, mode }` (the card as accepted), `keys` the
 * accepted key set; `redraw()` draws the page again after a change.
 */
export async function panel(p, ui, library, keys, redraw) {
  const el = ui.el;
  // The library may have answered since the last sync.
  await store.pull(p).catch(() => 0);
  await absorb(p).catch(() => 0);
  const name = library.name || library.address;
  const value = await accessOf(p, library.library);
  const line = el("p", { class: "muted", role: "status" });
  const box = el("section", { class: "hub-access" }, el("h3", {}, "Its catalog"));
  const ownName = async () => {
    const profile = await store.get(p, "profile", "profile").catch(() => null);
    return (profile && profile.display_name) || p.name;
  };
  if (value) {
    const state = stateOf(value);
    line.textContent = stateText(value, name);
    box.append(line);
    const actions = el("div", { class: "hub-access-actions" });
    if (state === "sending") {
      const who = value.who || await ownName();
      actions.append(button(ui, value.hub ? "Send it again" : "Send it now", async () => {
        await resend(p, value, keys, who, value.message || "");
        await redraw();
      }, line, "primary"));
    }
    if (state === "sent" || state === "sending") {
      actions.append(button(ui, "Cancel the request", async () => {
        await cancel(p, value);
        await redraw();
      }, line));
    }
    if (state === "granted") {
      actions.append(el("a", { class: "button primary", href: otherCatalogUrl(value) }, "Open its catalog"), " ");
      // When it is usually online: only once access is granted (S7), from its
      // catalog kept here.
      const kept = await store.catalogGet(p, `x/${value.library}/index`).catch(() => null);
      const when = kept && windowText(kept.window);
      if (when) {
        box.append(el("p", { class: "muted" }, `${name} is ${when}.`));
      }
      actions.append(button(ui, "Leave", async () => {
        if (!confirm(`Give up your access to ${name}'s catalog? You can ask again later.`)) {
          return;
        }
        await leave(p, value);
        await redraw();
      }, line));
    }
    if (state === "declined" || state === "expired" || state === "removed") {
      actions.append(button(ui, "Ask again", async () => {
        if (state === "expired") {
          await cancel(p, value).catch(() => dismiss(p, value));
        } else {
          await dismiss(p, value);
        }
        await redraw();
      }, line, "primary"), button(ui, "Forget", async () => {
        await dismiss(p, value);
        await redraw();
      }, line));
    }
    box.append(actions);
    return box;
  }
  if (library.mode !== "on_request") {
    box.append(el("p", { class: "muted" }, `${name} answers only its own members.`));
    return box;
  }
  if (!store.hasPersonal(p)) {
    box.append(el("p", { class: "hint" }, `${name} takes requests for its catalog. This device does not hold your personal key: ask from one of your other devices.`));
    return box;
  }
  const limits = JSON.parse((await account.wasm()).accessLimits());
  const who = el("input", { type: "text", id: "hub-access-name", maxlength: String(limits.name), value: await ownName(), autocomplete: "nickname", required: "" });
  const message = el("textarea", { id: "hub-access-message", maxlength: String(limits.message), rows: "3", "aria-describedby": "hub-access-hint" });
  const form = el("form", { class: "hub-access-form" },
    el("p", {}, `${name} takes requests for its catalog and answers each one.`),
    el("label", { for: "hub-access-name" }, "Your name, as the library sees it"), who,
    el("label", { for: "hub-access-message" }, "Who you are (optional)"), message,
    el("p", { class: "hint", id: "hub-access-hint" }, privacyText(p, library, name)),
    el("button", { type: "submit", class: "primary" }, "Ask for the catalog"),
    line);
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const submit = form.querySelector("button[type=submit]");
    submit.disabled = true;
    try {
      await ask(p, library, keys, who.value.trim(), message.value.trim());
      await redraw();
    } catch (e) {
      if (library.hub && await accessOf(p, library.library)) {
        // It may have arrived: kept, to be sent again as it is.
        const again = await panel(p, ui, library, keys, redraw);
        again.append(el("p", { role: "alert" }, e && e.message ? e.message : "The request was not sent."));
        box.replaceWith(again);
        return;
      }
      line.textContent = e && e.message ? e.message : "The request was not sent.";
      line.setAttribute("role", "alert");
      submit.disabled = false;
    }
  });
  box.append(form);
  return box;
}

/**
 * My account's list of other libraries for account `p` (none: null): each request or
 * grant with its state and a link to the library's page.
 */
export async function listSection(p, ui) {
  const el = ui.el;
  await absorb(p).catch(() => 0);
  const values = await all(p);
  if (!values.length) {
    return null;
  }
  const list = el("ul", { class: "hub-access-list" });
  for (const value of values) {
    const handle = value.hub ? value.address : String(value.address || "").split("@")[0];
    const name = value.name || value.address;
    const item = el("li", {},
      el("a", { href: `${store.base}/to#${encodeURIComponent(handle)}` }, name), " ",
      el("span", { class: "muted" }, `<${value.address}>`), el("br"),
      el("span", {}, stateText(value, name)));
    if (stateOf(value) === "granted") {
      item.append(" ", el("a", { href: otherCatalogUrl(value) }, "Open its catalog"));
    }
    list.append(item);
  }
  return el("section", { class: "hub-access-section" }, list);
}
