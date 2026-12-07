// Mail between people on one hub (V3 Phase 53): letters sealed from the writer's mail
// key to the reader's (the WASM bindings `sealMail` and `openMail`,
// shelfgauge_core::mail). The mail key comes from the personal key: its seed is
// HMAC-SHA256(personal key, "shelfgauge mail seed v1"), made here with the personal
// key's WebCrypto HMAC key (it never leaves WebCrypto), and its public half is put on
// the hub (`PUT /api/mail/key`) so people can write.
//
// The hub delivers a letter as a `mail` record of the account with its stamp (who
// sent it, their address, their key, when). `absorb` takes each into a personal
// record `letter` (`in:<sender>:<letter id>`; the home library reads none of it, S1)
// and deletes the `mail` record. The writer's key is checked first against the
// person's `contact` record (pinned at the first letter or look-up, S14; by account
// id, not by address: names change): a key that differs holds their letters until
// the person decides (Continue, or delete them). A library's key is checked against
// its `pin` (lookup.js), where a change signed by its previous keys is no warning.
// The time shown is the hub's, never the writer's own claim.
//
// A letter written here is a personal record `letter` (`out:<recipient>:<id>`) before
// it goes out; a resend uses the same id (the hub delivers it once). Text from the hub
// and from letters goes in as text only.
import * as account from "./account.js";
import * as c from "./crypto.js";
import * as lookup from "./lookup.js";
import * as store from "./store.js";

const SEED_LABEL = new TextEncoder().encode("shelfgauge mail seed v1");
// The longest letter text, in characters and in UTF-8 bytes: sealed, it fits the
// hub's default letter size whatever the script (as the library's replies).
const MAX_TEXT_CHARS = 6000;
const MAX_TEXT_BYTES = 12000;
const LETTER = "letter";
const CONTACT = "contact";
// Accepted keys kept per contact (an older letter still opens after a key change).
const MAX_KEYS = 4;

/** A date and time in words, in English as the rest of the app. */
const WHEN = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit" });

export function when(seconds) {
  return WHEN.format(new Date(seconds * 1000));
}

function nowS() {
  return Math.floor(Date.now() / 1000);
}

function random(n) {
  return crypto.getRandomValues(new Uint8Array(n));
}

/** The mail seed of a personal key generation `g` (`{ key_id, mac }`). */
async function seedOf(g) {
  return new Uint8Array(await crypto.subtle.sign("HMAC", g.mac, SEED_LABEL));
}

/** The personal key generation `keyId` held for account `p`, or null. */
function generationOf(p, keyId) {
  return [p.personal, ...(p.older || [])].find((g) => g && g.key_id === keyId) || null;
}

// The accounts whose key was put on the hub in this page's life.
const published = new Set();

/**
 * Puts account `p`'s mail key (of the newest personal key generation held here) on
 * the hub, once per page load. A device without the personal key puts nothing; the
 * hub's refusal of a key it holds newer is quiet.
 */
export async function publishKey(p) {
  if (!p.personal || published.has(p.account)) {
    return;
  }
  const wasm = await account.wasm();
  const seed = await seedOf(p.personal);
  const response = await store.api("mail/key", store.json("PUT", {
    generation: p.personal.key_id,
    public: c.base64url(wasm.mailPublic(seed)),
  }), p.token);
  seed.fill(0);
  if (response.ok || response.status === 409 || response.status === 400) {
    published.add(p.account);
  }
}

/** The `contact` record of `id` (an account's or a library's public id), or null. */
function contactOf(p, id) {
  return store.get(p, CONTACT, id).catch(() => null);
}

/** Every contact of account `p`, by id. */
async function contacts(p) {
  const list = await store.records(p, CONTACT).catch(() => []);
  return new Map(list.map((r) => [r.id, r.value]));
}

function knows(contact, publicKey) {
  return Boolean(contact && (contact.keys || []).some((k) => k.public === publicKey));
}

/** `contact` with key `{ generation, public }` accepted (the pending one dropped). */
function accept(contact, key) {
  const keys = (contact.keys || []).filter((k) => k.public !== key.public);
  keys.push({ generation: key.generation, public: key.public });
  keys.sort((a, b) => a.generation - b.generation);
  contact.keys = keys.slice(-MAX_KEYS);
  delete contact.pending;
  return contact;
}

async function keepContact(p, contact) {
  contact.updated_at = nowS();
  await store.write(p, CONTACT, contact.account, contact);
}

/** A new contact record. */
function newContact(id, kind, address, library) {
  return { account: id, kind, address, library, name: "", keys: [] };
}

/** The full address of a library's handle on this hub. */
async function libraryAddress(handle) {
  const wasm = await account.wasm();
  try {
    return JSON.parse(wasm.parseAddress(handle, account.hubName(), "", true)).full;
  } catch (e) {
    return handle;
  }
}

/**
 * Whether the library key of `stamp` is the library's as pinned (looked up again and
 * judged by lookup.js; a change signed by its previous keys moves the pin on).
 */
async function libraryKeyHolds(p, stamp) {
  try {
    const keys = await lookup.currentKeys(p, await libraryAddress(stamp.address));
    return keys.generation === stamp.generation && keys.mail === stamp.public;
  } catch (e) {
    if (e instanceof lookup.KeysNotTaken) {
      return false;
    }
    throw e;
  }
}

/** The id of the `letter` record of a letter in from `sender`, or out to `to`. */
function letterId(direction, other, id) {
  return `${direction}:${other}:${id}`;
}

/**
 * Takes the letters the hub delivered to account `p` into its `letter` records (see
 * the module) and deletes the `mail` records taken, or that do not open (junk). A
 * letter sealed to a generation this device does not hold, and one whose writer's key
 * waits for the person's decision, are left. Returns `{ taken, held }`.
 */
export async function absorb(p) {
  const out = { taken: 0, held: 0 };
  if (!store.hasPersonal(p)) {
    return out;
  }
  const records = await store.mailRecords(p);
  if (!records.length) {
    return out;
  }
  const wasm = await account.wasm();
  const known = await contacts(p);
  const checkedLibraries = new Map();
  for (const record of records) {
    const stamp = record.stamp;
    if (!stamp || typeof stamp.public !== "string" || typeof stamp.letter !== "string") {
      continue; // A stamp of a later shelfgauge, or before the hub kept keys.
    }
    const id = letterId("in", stamp.sender, stamp.letter);
    if (await store.get(p, LETTER, id).catch(() => null)) {
      await store.remove(p, store.MAIL_KIND, record.id);
      out.taken += 1;
      continue;
    }
    let contact = known.get(stamp.sender) || newContact(stamp.sender, stamp.kind, stamp.address, stamp.library);
    if (!knows(contact, stamp.public)) {
      let holds;
      if (stamp.kind === "library") {
        const key = `${stamp.sender}:${stamp.public}`;
        if (!checkedLibraries.has(key)) {
          try {
            checkedLibraries.set(key, await libraryKeyHolds(p, stamp));
          } catch (e) {
            continue; // Offline: the next sync.
          }
        }
        holds = checkedLibraries.get(key);
      } else {
        // Trust on first use: the first key of a person is pinned.
        holds = !(contact.keys || []).length;
      }
      const key = { generation: stamp.generation, public: stamp.public };
      if (!holds) {
        if (!contact.pending || contact.pending.public !== stamp.public) {
          contact.pending = Object.assign({ at: stamp.at }, key);
          contact.address = stamp.address;
          await keepContact(p, contact);
          known.set(stamp.sender, contact);
        }
        out.held += 1;
        continue;
      }
      contact = accept(contact, key);
    }
    let keyId;
    try {
      keyId = wasm.sealedKeyId(record.data);
    } catch (e) {
      keyId = null;
    }
    const g = keyId === null ? null : generationOf(p, keyId);
    if (keyId !== null && !g) {
      continue; // Sealed to a generation of the personal key this device lacks.
    }
    let letter = null;
    if (g) {
      const seed = await seedOf(g);
      try {
        letter = JSON.parse(wasm.openMail(seed, c.unbase64url(stamp.public), stamp.sender, p.account, stamp.letter, record.data));
      } catch (e) {
        letter = null;
      } finally {
        seed.fill(0);
      }
    }
    if (letter) {
      await store.write(p, LETTER, id, {
        id,
        dir: "in",
        with: stamp.sender,
        letter: stamp.letter,
        at: Number(stamp.at) || nowS(),
        name: String((letter.from && letter.from.name) || ""),
        text: String(letter.text || ""),
        attachments: Array.isArray(letter.attachments) ? letter.attachments : [],
        reply_to: letter.reply_to || null,
        by_person: Boolean(letter.by_person),
        auto: Boolean(letter.auto),
        read: false,
        updated_at: Number(stamp.at) || nowS(),
      });
      contact.kind = stamp.kind;
      contact.address = stamp.address;
      contact.library = stamp.library;
      if (stamp.kind === "person" && letter.from && letter.from.name) {
        contact.name = String(letter.from.name);
      }
      contact.last_at = Math.max(Number(contact.last_at) || 0, Number(stamp.at) || 0);
      await keepContact(p, contact);
      known.set(stamp.sender, contact);
      out.taken += 1;
    }
    // Taken, or junk under this account's own key: off the hub.
    await store.remove(p, store.MAIL_KIND, record.id);
  }
  if (out.taken) {
    store.push(p).catch(() => {});
  }
  return out;
}

/** Every letter of account `p`, oldest first (by the hub's time). */
export async function letters(p) {
  const list = await store.records(p, LETTER).catch(() => []);
  return list.map((r) => r.value).sort((a, b) => a.at - b.at || String(a.id).localeCompare(String(b.id)));
}

/** The number of letters in not read yet (from what is kept here). */
export async function unread(p) {
  if (!p) {
    return 0;
  }
  return (await letters(p)).filter((l) => l.dir === "in" && !l.read).length;
}

/** The conversations of account `p`, newest first: `{ contact, letters, unread }`. */
export async function conversations(p) {
  const known = await contacts(p);
  const byWith = new Map();
  for (const l of await letters(p)) {
    if (!byWith.has(l.with)) {
      byWith.set(l.with, []);
    }
    byWith.get(l.with).push(l);
  }
  for (const [id, contact] of known) {
    if (contact.pending && !byWith.has(id)) {
      byWith.set(id, []);
    }
  }
  return [...byWith.entries()]
    .map(([id, list]) => ({
      contact: known.get(id) || newContact(id, "person", "", ""),
      letters: list,
      unread: list.filter((l) => l.dir === "in" && !l.read).length,
    }))
    .sort((a, b) => lastAt(b) - lastAt(a));
}

function lastAt(conversation) {
  const l = conversation.letters[conversation.letters.length - 1];
  return l ? l.at : Number(conversation.contact.pending && conversation.contact.pending.at) || 0;
}

/** Marks the letters from `id` read. */
export async function markRead(p, id) {
  let changed = false;
  for (const l of await letters(p)) {
    if (l.with === id && l.dir === "in" && !l.read) {
      l.read = true;
      l.updated_at = nowS();
      await store.write(p, LETTER, l.id, l);
      changed = true;
    }
  }
  if (changed) {
    store.push(p).catch(() => {});
  }
}

/** Deletes this account's copy of letter `id` (S19: never the other side's). */
export async function deleteLetter(p, id) {
  await store.remove(p, LETTER, id);
  store.push(p).catch(() => {});
}

/** Deletes every letter with `id` here, and the letters held from them. */
export async function deleteConversation(p, id) {
  for (const l of await letters(p)) {
    if (l.with === id) {
      await store.remove(p, LETTER, l.id);
    }
  }
  for (const r of await store.mailRecords(p)) {
    if (r.stamp && r.stamp.sender === id) {
      await store.remove(p, store.MAIL_KIND, r.id);
    }
  }
  store.push(p).catch(() => {});
}

/**
 * Accepts the changed key of contact `id` (the person decided to trust it): their held
 * letters open with the next `absorb`.
 */
export async function trustKey(p, id) {
  const contact = await contactOf(p, id);
  if (!contact || !contact.pending) {
    return;
  }
  await keepContact(p, accept(contact, contact.pending));
  store.push(p).catch(() => {});
}

// ---- Writing ----

/** A refusal of the hub or of this app, for the person. */
export class NotSent extends Error {
  constructor(message, code, kept = null) {
    super(message);
    this.code = code;
    // The letter kept here as not sent (Send again), if one was.
    this.kept = kept;
  }
}

/** Thrown when the recipient's key differs from the one pinned: the person decides. */
export class KeyChanged extends Error {
  constructor(message, contact, key) {
    super(message);
    this.contact = contact;
    this.key = key;
  }
}

function refusal(status, code, message, retryAfter) {
  switch (code) {
    case "not_allowed":
      return "This person does not take letters from you.";
    case "no_mail_key":
      return "This person cannot receive letters yet: they have not opened the app since letters came.";
    case "mail_limit":
    case "rate_limited": {
      const hours = retryAfter ? Math.ceil(retryAfter / 3600) : 0;
      return hours > 1 ? `You wrote many letters today: try again in about ${hours} hours.` : "You wrote many letters today: try again later.";
    }
    case "quota_exceeded":
      return "Their library is nearly full: the letter cannot be kept there now.";
    case "probation":
      return "Your library is new on this hub: for now you write only to people of your library.";
    case "mail_paused":
      return "The hub's operator paused letters for now: try again later.";
    case "closed":
      return "This library takes no letters.";
    case "own_library":
      return "This is your own library: write to its people instead.";
    case "no_such_address":
      return "No one has this address any more.";
    case "suspended":
      return "The hub's operator suspended your account or library: no letters for now.";
    case "stale_sender_key":
      return "This device holds an older key of yours: get your new one here (My account), then Send again.";
    case "too_large":
      return "This letter is too long for the hub: shorten it.";
    default:
      return message || `The hub refused the letter (${status}).`;
  }
}

/**
 * Looks up `text` (a person's address `name.library`, or a library's `library`) for
 * account `p`: `{ kind, id, address, name, key: { generation, public } }`. The key is
 * judged against the pin (a person's `contact`, a library's `pin`); a change throws
 * KeyChanged.
 */
export async function find(p, text, { needKey = true } = {}) {
  const wasm = await account.wasm();
  let parsed;
  try {
    parsed = JSON.parse(wasm.parseAddress(text.trim(), account.hubName(), "", true));
  } catch (e) {
    throw new NotSent(e && e.message ? e.message : "This is not an address.", "address");
  }
  if (parsed.kind === "pattern") {
    throw new NotSent("Give one address, such as olga.smiths.", "address");
  }
  if (parsed.kind === "library") {
    let keys;
    try {
      keys = await lookup.currentKeys(p, parsed.full);
    } catch (e) {
      throw new NotSent(e.message, "keys");
    }
    const pins = await store.records(p, "pin").catch(() => []);
    const pin = pins.find((r) => r.value && r.value.address === parsed.full);
    if (!pin) {
      throw new NotSent(`Look ${parsed.full} up first (Find a library).`, "keys");
    }
    return { kind: "library", id: pin.value.library, address: parsed.handle, full: parsed.full, name: "", key: { generation: keys.generation, public: keys.mail } };
  }
  const handle = parsed.full.split("@")[0];
  const response = await store.api("lookup", store.json("POST", { address: handle }), p.token);
  if (response.status === 404) {
    throw new NotSent(`No one has the address ${parsed.full}.`, "no_such_address");
  }
  if (!response.ok) {
    const body = await response.json().catch(() => ({}));
    throw new NotSent(body.message || `The hub refused the look-up (${response.status}).`, body.error);
  }
  const found = await response.json();
  if (found.kind !== "person" || typeof found.account !== "string") {
    throw new NotSent(`${parsed.full} is not a person's address.`, "address");
  }
  if (!found.mail) {
    if (!needKey) {
      return { kind: "person", id: found.account, address: found.address, full: parsed.full, name: "", key: null };
    }
    throw new NotSent(`${parsed.full} cannot receive letters yet.`, "no_mail_key");
  }
  const key = { generation: found.mail.generation, public: found.mail.public };
  const contact = (await contactOf(p, found.account)) || newContact(found.account, "person", found.address, found.library);
  contact.address = found.address;
  contact.library = found.library;
  if (!knows(contact, key.public)) {
    if ((contact.keys || []).length) {
      throw new KeyChanged(`The keys of ${parsed.full} changed. It may be a new start of their account, or someone posing as them.`, contact, key);
    }
    accept(contact, key);
  }
  await keepContact(p, contact);
  return { kind: "person", id: found.account, address: found.address, full: parsed.full, name: contact.name || "", key };
}

/** This account's name in letters: as it appears in its library. */
async function myName(p) {
  const profile = await store.get(p, "profile", "profile").catch(() => null);
  return String((profile && profile.display_name) || p.name).slice(0, 64);
}

/** The newest accepted key of contact `id`, or null. */
async function pinnedKey(p, id) {
  const contact = await contactOf(p, id);
  const keys = (contact && contact.keys) || [];
  return keys.length ? keys[keys.length - 1] : null;
}

/**
 * Writes the letter `text` from account `p` to `to` (`{ kind, id, address, key? }`,
 * as `find` gives it or a conversation's contact), answering `replyTo` (a letter id)
 * if given: kept here first, then sent. Throws NotSent or KeyChanged; the letter then
 * stays here as not sent (Send again).
 */
export async function write(p, to, text, { replyTo = null, attachments = [] } = {}) {
  if (!p.personal) {
    throw new NotSent("This device does not hold your personal key: write from one that does.", "personal");
  }
  const clean = String(text || "").trim();
  if (!clean && !attachments.length) {
    throw new NotSent("Write something first.", "empty");
  }
  if ([...clean].length > MAX_TEXT_CHARS || new TextEncoder().encode(clean).length > MAX_TEXT_BYTES) {
    throw new NotSent(`A letter has at most ${MAX_TEXT_CHARS} characters (fewer in some scripts): shorten it.`, "long");
  }
  const letter = c.base64url(random(16));
  const id = letterId("out", to.id, letter);
  const value = {
    id, dir: "out", with: to.id, letter, at: nowS(), name: await myName(p), text: clean,
    attachments, reply_to: replyTo, state: "sending", read: true, updated_at: nowS(),
  };
  const contact = (await contactOf(p, to.id)) || newContact(to.id, to.kind, to.address, to.library || "");
  contact.kind = to.kind;
  contact.address = to.address || contact.address;
  contact.last_at = value.at;
  if (to.key && !knows(contact, to.key.public)) {
    accept(contact, to.key);
  }
  await keepContact(p, contact);
  await store.write(p, LETTER, id, value);
  return send(p, value);
}

/** Sends (again) the letter `value` written here; the letter as kept after. */
export async function send(p, value) {
  const wasm = await account.wasm();
  const contact = await contactOf(p, value.with);
  const library = contact && contact.kind === "library";
  let key = await pinnedKey(p, value.with);
  if (!key) {
    throw new NotSent("Their key is not known here: write to them from New letter.", "keys");
  }
  const letter = {
    id: value.letter, at: value.at, from: { name: value.name }, text: value.text,
    attachments: value.attachments || [],
  };
  if (value.reply_to) {
    letter.reply_to = value.reply_to;
  }
  for (let attempt = 0; attempt < 2; attempt++) {
    const seed = await seedOf(p.personal);
    let data;
    try {
      data = wasm.sealMail(seed, c.unbase64url(key.public), key.generation, p.account, value.with, JSON.stringify(letter), random(32));
    } catch (e) {
      throw new NotSent(e && e.message === "text" ? "This letter is too long." : "This letter cannot be sealed.", "letter");
    } finally {
      seed.fill(0);
    }
    const body = {
      to: value.with, library, id: value.letter, generation: key.generation,
      from_generation: p.personal.key_id, data: c.base64url(data),
    };
    let response;
    try {
      response = await store.api("mail", store.json("POST", body), p.token);
    } catch (e) {
      throw new NotSent(navigator.onLine ? "The hub cannot be reached: the letter waits here (Send again)." : "Offline: the letter waits here (Send again).", "offline", value);
    }
    if (response.ok) {
      const answer = await response.json().catch(() => ({}));
      value.state = "sent";
      value.sent_at = Number(answer.delivered_at) || nowS();
      delete value.error;
      value.updated_at = nowS();
      await store.write(p, LETTER, value.id, value);
      store.push(p).catch(() => {});
      return value;
    }
    const answer = await response.json().catch(() => ({}));
    if (answer.error === "stale_keys" && attempt === 0) {
      // Their key changed since it was pinned: looked up again, and judged.
      try {
        key = (await find(p, contact.address)).key;
      } catch (e) {
        e.letter = value;
        throw e;
      }
      continue;
    }
    value.state = "failed";
    value.error = answer.error || String(response.status);
    value.updated_at = nowS();
    await store.write(p, LETTER, value.id, value);
    const retry = Number(response.headers.get("Retry-After")) || 0;
    throw new NotSent(refusal(response.status, answer.error, answer.message, retry), answer.error, value);
  }
  throw new NotSent("Their keys keep changing: try again later.", "keys", value);
}

// ---- Mail settings ----

/** Account `p`'s mail settings on the hub: `{ mail_from, allowed, blocked, ... }`. */
export async function settings(p) {
  const response = await store.api("mail/settings", {}, p.token);
  if (!response.ok) {
    throw new Error(`mail settings: ${response.status}`);
  }
  return response.json();
}

async function post(p, path, body, method = "POST") {
  const response = await store.api(path, store.json(method, body), p.token);
  if (!response.ok) {
    const answer = await response.json().catch(() => ({}));
    throw new NotSent(answer.message || `The hub refused it (${response.status}).`, answer.error);
  }
}

/** Sets who may write to account `p`: `library` or `contacts`. */
export function setMailFrom(p, mailFrom) {
  return post(p, "mail/settings", { mail_from: mailFrom }, "PUT");
}

/** Allows, disallows, blocks or unblocks account `id` (`action`). */
export function setPerson(p, action, id) {
  return post(p, `mail/${action}`, { account: id });
}

// ---- The page `/mail` ----

let ui = null;
// A line shown once above the page at its next drawing.
let flash = "";

function button(text, fn, { cls = "", status = null } = {}) {
  const b = ui.el("button", { type: "button", class: cls }, text);
  b.addEventListener("click", async () => {
    b.disabled = true;
    try {
      await fn();
    } catch (e) {
      if (status) {
        status.textContent = e && e.message ? e.message : String(e);
      } else {
        alert(e && e.message ? e.message : String(e));
      }
    } finally {
      b.disabled = false;
    }
  });
  return b;
}

/** The name and address of a contact (S18: the address always beside the name). */
function who(contact, full) {
  const el = ui.el;
  const address = full(contact);
  const name = contact.kind === "library" ? "" : contact.name;
  return name
    ? [el("strong", {}, name), " ", el("span", { class: "muted" }, `<${address}>`)]
    : [el("strong", {}, address)];
}

/** An attachment in words. */
export function attachmentText(a) {
  const book = a && typeof a.book === "object" && a.book ? a.book : a || {};
  const title = String(book.title || a.title || "");
  const authors = Array.isArray(book.authors) ? book.authors.join(", ") : String(book.authors || a.authors || "");
  switch (a && a.type) {
    case "book":
      return authors ? `A book: ${title} by ${authors}` : `A book: ${title}`;
    case "quote":
      return title ? `A quote from ${title}: “${a.text || ""}”` : `A quote: “${a.text || ""}”`;
    case "place":
      return title ? `A place in ${title}` : "A place in a book";
    default:
      return "Something this version cannot show";
  }
}

function letterNode(p, l, contact, full, redraw) {
  const el = ui.el;
  const mine = l.dir === "out";
  const head = el("p", { class: "hub-letter-head" },
    el("strong", {}, mine ? "You" : (contact.kind === "library" ? `${full(contact)}` : (l.name || full(contact)))),
    " ", el("span", { class: "muted" }, `· ${when(l.at)}`));
  if (!mine && contact.kind === "library" && l.name) {
    head.append(" ", el("span", { class: "muted" }, `· signed ${l.name}`));
  }
  const node = el("li", { class: mine ? "hub-letter out" : "hub-letter in" }, head);
  if (l.text) {
    node.append(el("p", { class: "hub-letter-text" }, l.text));
  }
  for (const a of l.attachments || []) {
    node.append(el("p", { class: "muted" }, attachmentText(a)));
  }
  const status = el("span", { class: "muted", role: "status" });
  const actions = el("div", { class: "hub-letter-actions" });
  if (mine && l.state !== "sent") {
    status.textContent = l.state === "failed" ? `Not sent: ${refusal(0, l.error, "")}` : "Not sent yet.";
    actions.append(button("Send again", async () => {
      await send(p, l);
      redraw();
    }, { status }));
  }
  actions.append(button("Delete", async () => {
    if (confirm("Delete this letter here? The other side keeps their copy.")) {
      await deleteLetter(p, l.id);
      redraw();
    }
  }, { status }));
  node.append(actions, status);
  return node;
}

/** The form to write `to` (a conversation's contact), or to look someone up. */
function writeForm(p, { to = null, replyTo = null, mailFrom = null, done }) {
  const el = ui.el;
  const status = el("p", { role: "status", class: "muted" });
  const text = el("textarea", { rows: "5", name: "text", maxlength: String(MAX_TEXT_CHARS), "aria-label": to ? "Reply" : "Your letter" });
  const fields = [];
  let address = null;
  if (!to) {
    address = el("input", { type: "text", name: "to", autocomplete: "off", spellcheck: "false", autocapitalize: "none", placeholder: "olga.smiths", id: "hub-mail-to" });
    fields.push(el("label", { for: "hub-mail-to" }, "To"), address);
  }
  const submit = el("button", { type: "submit", class: "primary" }, to ? "Reply" : "Send");
  const form = el("form", { class: "hub-mail-form" }, ...fields, text, submit, status);
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    submit.disabled = true;
    status.textContent = "Sending…";
    let target = to;
    try {
      if (!target) {
        target = await find(p, address.value);
      }
      await write(p, target, text.value, { replyTo });
      status.textContent = "";
      text.value = "";
      const outside = target.kind === "person" && target.address && !target.address.endsWith(`.${p.handle}`);
      const mode = outside ? (mailFrom || ((await settings(p).catch(() => null)) || {}).mail_from) : null;
      if (mode === "library") {
        flash = "Sent. You take letters only from people of your library, so they cannot reply: choose “people I write to” in My account → Mail settings.";
      }
      done(target.id);
    } catch (e) {
      if (e instanceof KeyChanged) {
        status.replaceChildren(el("span", {}, `${e.message} Continue only if you trust it, e.g. they told you so. `),
          button("Continue", async () => {
            await keepContact(p, accept(e.contact, e.key));
            if (e.letter) {
              // The letter is kept: sent again with the key now trusted.
              await send(p, e.letter);
              status.textContent = "";
              text.value = "";
              done(e.letter.with);
            } else {
              form.requestSubmit();
            }
          }, { status }));
      } else if (e instanceof NotSent && e.kept) {
        // Kept here as not sent: shown in the conversation with Send again.
        flash = e.message;
        text.value = "";
        status.textContent = "";
        done(e.kept.with);
      } else {
        status.textContent = e && e.message ? e.message : String(e);
      }
    } finally {
      submit.disabled = false;
    }
  });
  return form;
}

/** The fragment's conversation (`#with=<id>`), or null. */
function wanted() {
  const m = /^#with=([0-9a-f]{32})$/.exec(location.hash);
  return m ? m[1] : null;
}

/**
 * The page `/mail`: the conversations kept here at once, then the hub's new letters.
 * `helpers` are the app's (`el`, `show`, `pageTabs`, `signedOut`, `syncAccount`).
 */
export async function mailPage(helpers) {
  ui = helpers;
  const el = ui.el;
  let p = await store.current();
  if (!p) {
    ui.show(...ui.pageTabs("mail", { title: "Mail" }), el("p", {}, "Sign in first: letters are kept in your account."),
      el("p", {}, el("a", { class: "button primary", href: `${store.base}/signin` }, "Sign in")));
    return;
  }
  const host = account.hubName();
  const full = (contact) => (contact.address ? `${contact.address}@${host}` : "someone");
  let mailFrom = null;
  const draw = async () => {
    const list = await conversations(p);
    const open = wanted();
    const nodes = [...ui.pageTabs("mail", { title: "Mail" })];
    if (flash) {
      nodes.push(el("div", { class: "notice hub-notice", role: "status" }, el("span", {}, flash)));
      flash = "";
    }
    if (!p.personal) {
      nodes.push(el("p", { class: "hint" }, "This device does not hold your personal key: your letters are on your other devices."));
    }
    if (open) {
      const conv = list.find((x) => x.contact.account === open) || { contact: newContact(open, "person", "", ""), letters: [] };
      nodes.push(el("p", {}, el("a", { href: `${store.base}/mail` }, "← All letters")));
      nodes.push(el("h2", { class: "hub-mail-with" }, ...who(conv.contact, full)));
      if (conv.contact.pending) {
        const warning = el("div", { class: "notice error", role: "alert" },
          el("span", {}, `The keys of ${full(conv.contact)} changed: their new letters wait. It may be a new start of their account, or someone posing as them. Continue only if you trust it, e.g. they told you so.`),
          button("Continue", async () => {
            await trustKey(p, open);
            await absorb(p);
            draw();
          }),
          button("Delete their new letters", async () => {
            for (const r of await store.mailRecords(p)) {
              if (r.stamp && r.stamp.sender === open) {
                await store.remove(p, store.MAIL_KIND, r.id);
              }
            }
            const contact = await contactOf(p, open);
            if (contact) {
              delete contact.pending;
              await keepContact(p, contact);
            }
            store.push(p).catch(() => {});
            draw();
          }));
        nodes.push(warning);
      }
      const letters = el("ul", { class: "hub-letters" });
      for (const l of conv.letters) {
        letters.append(letterNode(p, l, conv.contact, full, draw));
      }
      nodes.push(letters);
      const last = [...conv.letters].reverse().find((l) => l.dir === "in");
      if (conv.contact.kind === "library" && !last) {
        nodes.push(el("p", { class: "hint" }, "The library replies here when it answers."));
      }
      nodes.push(writeForm(p, {
        to: { kind: conv.contact.kind, id: open, address: conv.contact.address, library: conv.contact.library },
        replyTo: last ? last.letter : null,
        mailFrom,
        done: () => draw(),
      }));
      const actions = el("div", { class: "hub-device-actions" },
        button("Delete the conversation", async () => {
          if (confirm("Delete every letter with them here? They keep their copies.")) {
            await deleteConversation(p, open);
            location.hash = "";
          }
        }));
      if (conv.contact.kind === "person") {
        actions.append(button("Block", async () => {
          if (confirm(`Block ${full(conv.contact)}? The hub refuses their letters to you; they are not told.`)) {
            await setPerson(p, "block", open);
            await deleteConversation(p, open);
            location.hash = "";
          }
        }));
      }
      nodes.push(actions);
      ui.show(...nodes);
      if (conv.unread) {
        await markRead(p, open);
        refreshTab();
      }
      return;
    }
    const newLetter = el("details", { class: "hub-mail-new" }, el("summary", {}, "New letter"),
      writeForm(p, { mailFrom, done: (id) => { location.hash = `with=${id}`; } }),
      el("p", { class: "hint" }, "To a person, as name.library; to a library, its address. The hub sees who writes to whom and when, never what is written."));
    nodes.push(newLetter);
    if (!list.length) {
      nodes.push(el("p", { class: "muted" }, "No letters yet."));
    } else {
      const ul = el("ul", { class: "hub-conversations" });
      for (const conv of list) {
        const last = conv.letters[conv.letters.length - 1];
        const a = el("a", { href: `#with=${conv.contact.account}` }, ...who(conv.contact, full));
        const line = el("li", { class: conv.unread ? "unread" : "" }, a);
        if (conv.unread) {
          line.append(" ", el("span", { class: "hub-badge" }, String(conv.unread)));
        }
        if (conv.contact.pending) {
          line.append(" ", el("span", { class: "muted" }, "· keys changed"));
        }
        if (last) {
          line.append(el("br"), el("span", { class: "muted" }, `${last.dir === "out" ? "You: " : ""}${(last.text || "").slice(0, 80)} · ${when(last.at)}`));
        }
        ul.append(line);
      }
      nodes.push(ul);
    }
    ui.show(...nodes);
  };
  window.addEventListener("hashchange", () => draw());
  await draw();
  // Then the hub: new letters, the key put, the settings for the warning.
  try {
    p = await ui.syncAccount(p);
    mailFrom = (await settings(p).catch(() => null) || {}).mail_from || null;
    await draw();
    refreshTab();
  } catch (e) {
    if (e instanceof store.Unpaired) {
      ui.show(...ui.signedOut());
    }
  }
}

/** Puts the unread count into the Mail tab of the page, if there is one. */
export async function refreshTab() {
  const tab = document.querySelector("a[data-mail-tab]");
  if (!tab) {
    return;
  }
  const n = await unread(await store.current().catch(() => null)).catch(() => 0);
  tab.textContent = n ? `Mail (${n})` : "Mail";
  if (n) {
    tab.setAttribute("aria-label", `Mail, ${n} unread`);
  } else {
    tab.removeAttribute("aria-label");
  }
}

/**
 * My account's Mail settings for account `p` (`ui.el`): who may write, the people
 * allowed, the people blocked.
 */
export async function settingsSection(p, helpers) {
  ui = helpers;
  const el = ui.el;
  const section = el("section", { class: "hub-mail-settings" }, el("h3", {}, "Mail settings"));
  const status = el("p", { class: "muted", role: "status" });
  let s;
  try {
    s = await settings(p);
  } catch (e) {
    section.append(el("p", { class: "muted" }, "Offline: the settings are on the hub."));
    return section;
  }
  const host = account.hubName();
  const choice = (value, text) => {
    const input = el("input", { type: "radio", name: `mail-from-${p.account}`, value });
    input.checked = s.mail_from === value;
    input.addEventListener("change", async () => {
      try {
        await setMailFrom(p, value);
        status.textContent = "Saved.";
      } catch (e) {
        status.textContent = e.message;
      }
    });
    return el("label", { class: "check" }, input, " ", text);
  };
  section.append(
    el("p", {}, "Who may write to you:"),
    choice("library", "People of my library"),
    choice("contacts", "People of my library, people I write to, and people I allow"),
    el("p", { class: "hint" }, "The hub learns whom you allow and whom you block, never what you write."),
    status);
  const list = (title, entries, action, text) => {
    if (!entries.length) {
      return;
    }
    const ul = el("ul", {});
    for (const e of entries) {
      ul.append(el("li", {}, `<${e.address}@${host}> `, button(text, async () => {
        await setPerson(p, action, e.account);
        section.replaceWith(await settingsSection(p, helpers));
      }, { status })));
    }
    section.append(el("h4", {}, title), ul);
  };
  list("Allowed to write", s.allowed || [], "disallow", "Remove");
  list("Blocked", s.blocked || [], "unblock", "Unblock");
  // Allow someone by address (who has not written yet).
  const address = el("input", { type: "text", id: `hub-mail-allow-${p.account}`, autocomplete: "off", spellcheck: "false", autocapitalize: "none", placeholder: "olga.smiths" });
  const allowButton = el("button", { type: "submit" }, "Allow");
  const form = el("form", { class: "hub-mail-allow" },
    el("label", { for: `hub-mail-allow-${p.account}` }, "Allow letters from"), address, allowButton);
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    allowButton.disabled = true;
    try {
      // Allowing needs the account only, not a key yet.
      const found = await find(p, address.value, { needKey: false });
      if (found.kind !== "person") {
        throw new NotSent("Allow a person's address, such as olga.smiths.", "address");
      }
      await setPerson(p, "allow", found.id);
      section.replaceWith(await settingsSection(p, helpers));
    } catch (e) {
      status.textContent = e && e.message ? e.message : String(e);
    } finally {
      allowButton.disabled = false;
    }
  });
  section.append(form);
  return section;
}
