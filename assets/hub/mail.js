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
//
// People and libraries of other hubs (V3 Phase 59): a contact has `hub` and
// `hub_account` (their id there), its `address` the hub's name too, and is kept by its
// network id (elsewhere.js), as its letters are. This hub passes the letters on. When the
// other hub gives no answer, the letter may have arrived: it stays `sending` with that
// `error`, and Send again sends the same one. Groups are of one hub.
import * as access from "./access.js";
import * as account from "./account.js";
import * as c from "./crypto.js";
import * as elsewhere from "./elsewhere.js";
import * as lookup from "./lookup.js";
import * as store from "./store.js";

const SEED_LABEL = new TextEncoder().encode("shelfgauge mail seed v1");
// The longest letter text, in characters and in UTF-8 bytes: sealed, it fits the
// hub's default letter size whatever the script (as the library's replies).
const MAX_TEXT_CHARS = 6000;
const MAX_TEXT_BYTES = 12000;
// The longest quote of the letter a reply answers (shelfgauge_core::mail), and the
// start of a letter quoted when nothing in it is selected.
const MAX_QUOTE_CHARS = 500;
const QUOTE_START_CHARS = 300;
const LETTER = "letter";
const CONTACT = "contact";
// A star on a letter (V3 Phase 53.2): a personal record of its own, keyed by the
// letter's record id, so a star on one device and a read mark on another never undo
// each other (a letter record is rewritten whole).
const STAR = "star";
// A group conversation this account is in, was invited to or left (V3 Phase 53.1).
const GROUP = "group";
// Accepted keys kept per contact (an older letter still opens after a key change).
const MAX_KEYS = 4;

/** A date and time in words, in English as the rest of the app. */
const WHEN = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit" });

export function when(seconds) {
  return WHEN.format(new Date(seconds * 1000));
}

const TIME = new Intl.DateTimeFormat("en-GB", { hour: "2-digit", minute: "2-digit" });
const DAY = new Intl.DateTimeFormat("en-GB", { weekday: "short", day: "numeric", month: "short", year: "numeric" });

/** The time of day of `seconds`, as a letter's head shows it under its day's line. */
function timeOf(seconds) {
  return TIME.format(new Date(seconds * 1000));
}

/** The day of `seconds` in words: Today, Yesterday, or "Tue, 8 Dec 2026". */
export function dayOf(seconds, now = new Date()) {
  const day = new Date(seconds * 1000);
  const start = (d) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const days = Math.round((start(now) - start(day)) / 86_400_000);
  return days === 0 ? "Today" : days === 1 ? "Yesterday" : DAY.format(day);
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

/** Notes in `contact` that it is `id` of `hub` (null: of this hub, nothing to note). */
function placeAt(contact, hub, id) {
  if (hub) {
    contact.hub = hub;
    contact.hub_account = id;
  }
  return contact;
}

/** `contact` as the hub's calls name it: `{ id, hub }` (`hub` undefined for this one). */
function party(contact) {
  return contact.hub ? { id: contact.hub_account, hub: contact.hub } : { id: contact.account };
}

/**
 * The letters the hub delivered (store.mailRecords); in the stamp of one from another hub
 * the sender and their library by the ids they are kept by, `there` the sender's own id,
 * and the full address.
 */
async function delivered(p) {
  const out = [];
  for (const record of await store.mailRecords(p)) {
    const { hub, sender, library, address } = record.stamp;
    if (!hub) {
      out.push(record);
      continue;
    }
    out.push(Object.assign({}, record, {
      stamp: Object.assign({}, record.stamp, {
        sender: await elsewhere.key(hub, sender),
        library: await elsewhere.key(hub, library),
        address: elsewhere.address(hub, address),
        there: sender,
      }),
    }));
  }
  return out;
}

/**
 * Notes that `contact` (a person, its `address` set) had its address at `at` (the
 * hub's time): another person kept here under the same address is its former holder
 * (V3 Phase 54: their account was deleted, the name went to someone else later). The
 * later of the two gets `instead_of` until the person accepts it (`acceptHolder`), the
 * earlier `former`. The other contact is kept here, `contact` by the caller.
 */
export async function claimAddress(p, contact, at, known = null) {
  if (contact.kind !== "person" || !contact.address) {
    return;
  }
  contact.address_at = Math.max(Number(contact.address_at) || 0, at);
  // A late letter of a former holder: the later one stays as the person decided.
  const wasFormer = Boolean(contact.former);
  delete contact.former;
  for (const other of (known || await contacts(p)).values()) {
    if (other.account === contact.account || other.kind !== "person"
      || other.address !== contact.address || other.former) {
      continue;
    }
    const later = (Number(other.address_at) || 0) > contact.address_at;
    if (later && wasFormer) {
      contact.former = true;
      continue;
    }
    const [now, before] = later ? [other, contact] : [contact, other];
    before.former = true;
    delete before.instead_of;
    now.instead_of = { account: before.account, name: before.name || "" };
    await keepContact(p, other);
  }
}

/**
 * `claimAddress` for a look-up's answer: the hub names the current holder, so `contact`
 * is the latest whatever this device's clock says.
 */
async function claimCurrent(p, contact) {
  const known = await contacts(p);
  const latest = [...known.values()]
    .filter((other) => other.address === contact.address && other.account !== contact.account)
    .reduce((at, other) => Math.max(at, (Number(other.address_at) || 0) + 1), nowS());
  await claimAddress(p, contact, latest, known);
}

/** Accepts contact `id` as the new holder of its address (the person decided). */
export async function acceptHolder(p, id) {
  const contact = await contactOf(p, id);
  if (contact && contact.instead_of) {
    delete contact.instead_of;
    await keepContact(p, contact);
    store.push(p).catch(() => {});
  }
}

/** That the address of `contact` is now someone else's, for the person. */
function takenText(contact) {
  const before = contact.instead_of && contact.instead_of.name ? ` (${contact.instead_of.name})` : "";
  return `${contact.address} is now someone else than the person you knew there${before}.`;
}

/** The full address of a library's handle on this hub; one with its hub stays as it is. */
async function libraryAddress(handle) {
  const wasm = await account.wasm();
  try {
    return JSON.parse(wasm.parseAddress(handle, account.hubName())).full;
  } catch (e) {
    return handle;
  }
}

/**
 * Whether the library key of `stamp` is the library's as pinned (looked up again and
 * judged by lookup.js; a change signed by its previous keys moves the pin on). Throws
 * when the keys cannot be asked for now.
 */
async function libraryKeyHolds(p, stamp) {
  try {
    const keys = await lookup.currentKeys(p, await libraryAddress(stamp.address));
    return keys.generation === stamp.generation && keys.mail === stamp.public;
  } catch (e) {
    if (e instanceof lookup.KeysNotTaken && !(e instanceof lookup.KeysNotNow)) {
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
  const records = await delivered(p);
  if (!records.length) {
    return out;
  }
  const wasm = await account.wasm();
  const known = await contacts(p);
  const knownGroups = await groups(p);
  // Members who wrote under an older list, by group: sent the current one at the end.
  const behind = new Map();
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
    const contactNow = known.get(stamp.sender) || newContact(stamp.sender, stamp.kind, stamp.address, stamp.library);
    let contact = placeAt(contactNow, stamp.hub, stamp.there);
    if (!knows(contact, stamp.public)) {
      let holds;
      if (stamp.kind === "library") {
        const key = `${stamp.sender}:${stamp.public}`;
        if (!checkedLibraries.has(key)) {
          if (stamp.hub && elsewhere.isAway(stamp.hub)) {
            continue; // Asked again after a while.
          }
          try {
            checkedLibraries.set(key, await libraryKeyHolds(p, stamp));
          } catch (e) {
            if (stamp.hub && e instanceof lookup.KeysNotNow) {
              elsewhere.noteAway(stamp.hub);
            }
            continue; // Offline, or its hub is away: a later sync.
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
    let later = false;
    if (g) {
      const me = await elsewhere.me(p, stamp.hub).catch(() => null);
      if (!me) {
        continue; // Offline: the next sync.
      }
      const seed = await seedOf(g);
      try {
        letter = JSON.parse(wasm.openMail(seed, c.unbase64url(stamp.public), stamp.sender, me.id, stamp.letter, record.data, me.between));
      } catch (e) {
        letter = null;
        // It opened, but is out of the bounds this app knows (a larger group): kept on
        // the hub until the app is newer, never deleted as junk.
        later = Boolean(e) && ["letter", "group", "text", "name", "attachments"].includes(e.message);
      } finally {
        seed.fill(0);
      }
    }
    if (later) {
      continue;
    }
    // A group letter: its group's conversation, or hidden (shelfgauge_core::group).
    let inGroup = null;
    if (letter && letter.group && typeof letter.group === "object") {
      inGroup = await groupLetterIn(p, stamp, letter, knownGroups, behind).catch((e) => {
        console.error(e);
        return { drop: true };
      });
      if (inGroup.drop) {
        letter = null;
      }
    }
    if (letter) {
      const text = String(letter.text || "");
      await store.write(p, LETTER, id, Object.assign({
        id,
        dir: "in",
        with: stamp.sender,
        letter: stamp.letter,
        at: Number(stamp.at) || nowS(),
        name: String((letter.from && letter.from.name) || ""),
        text: String(letter.text || ""),
        attachments: Array.isArray(letter.attachments) ? letter.attachments : [],
        reply_to: letter.reply_to || null,
        quote: typeof letter.quote === "string" ? letter.quote.slice(0, MAX_QUOTE_CHARS) : "",
        by_person: Boolean(letter.by_person),
        auto: Boolean(letter.auto),
        read: false,
        updated_at: Number(stamp.at) || nowS(),
      }, inGroup ? Object.assign({
        from: stamp.sender,
        from_address: stamp.address,
        // A mark alone (joined, left, a new list) is a line in the thread, not unread.
        read: !text.trim() && inGroup.fields.mark !== MARK.invite,
      }, inGroup.fields) : {}));
      contact.kind = stamp.kind;
      contact.address = stamp.address;
      contact.library = stamp.library;
      if (stamp.kind === "person" && letter.from && letter.from.name) {
        contact.name = String(letter.from.name);
      }
      contact.last_at = Math.max(Number(contact.last_at) || 0, Number(stamp.at) || 0);
      await claimAddress(p, contact, Number(stamp.at) || 0, known);
      await keepContact(p, contact);
      known.set(stamp.sender, contact);
      out.taken += 1;
    }
    // Taken, or junk under this account's own key: off the hub.
    await store.remove(p, store.MAIL_KIND, record.id);
  }
  for (const [key, ids] of behind) {
    const g = knownGroups.get(key);
    await autoList(p, g, [...ids]).catch((e) => console.error(e));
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
  return (await letters(p)).filter((l) => l.dir === "in" && !l.read && !l.waiting).length;
}

/** The conversations of account `p`, newest first: `{ contact, letters, unread }`. */
export async function conversations(p) {
  return byConversation(await letters(p), await contacts(p));
}

/**
 * Letters `list` (oldest first) as direct conversations with the `known` contacts
 * (the letters of groups left out: groupConversations).
 */
function byConversation(list, known) {
  const byWith = new Map();
  for (const l of list) {
    if (l.group) {
      continue;
    }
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

/**
 * The group conversations of `groups` with their letters from `list` (oldest first),
 * newest first: `{ group, contact, letters, unread }` (`contact` names the group, its
 * `account` the group's key). A declined invitation is not listed; letters waiting
 * for a newer list, and quiet ones (a list alone), are not shown.
 */
function groupConversations(list, groups) {
  const out = [];
  for (const g of groups.values()) {
    if (g.state === "declined") {
      continue;
    }
    const mine = list.filter((l) => l.group === g.key && !l.waiting
      && !(l.quiet && !String(l.text || "").trim() && !l.event));
    out.push({
      group: g,
      contact: { account: g.key, kind: "group", name: g.name, address: "", count: (g.members || []).length },
      letters: mine,
      unread: mine.filter((l) => l.dir === "in" && !l.read).length,
    });
  }
  return out.sort((a, b) => lastAt(b) - lastAt(a));
}

function lastAt(conversation) {
  const l = conversation.letters[conversation.letters.length - 1];
  return l ? l.at : Number(conversation.contact.pending && conversation.contact.pending.at) || 0;
}

/** Marks the letters from `id` read (among `list`, the letters kept here by default). */
export async function markRead(p, id, list = null) {
  let changed = false;
  for (const l of list || await letters(p)) {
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

/** Deletes this account's copy of letter `id` (S19: never the other side's), and its star. */
export async function deleteLetter(p, id) {
  await store.remove(p, LETTER, id);
  if (await store.get(p, STAR, id).catch(() => null)) {
    await store.remove(p, STAR, id);
  }
  store.push(p).catch(() => {});
}

/** The ids of the letters starred here (V3 Phase 53.2). */
export async function stars(p) {
  const list = await store.records(p, STAR).catch(() => []);
  return new Set(list.filter((r) => r.value && r.value.starred).map((r) => r.id));
}

/**
 * Stars (`on`) or unstars letter `id`: a personal record `star` (`starred: false`
 * when unstarred, so the newer choice wins on every device).
 */
export async function setStar(p, id, on) {
  await store.write(p, STAR, id, { id, starred: Boolean(on), updated_at: nowS() });
  store.push(p).catch(() => {});
}

/** Deletes every letter with `id` here, and the letters held from them. */
export async function deleteConversation(p, id) {
  const starred = await stars(p);
  for (const l of await letters(p)) {
    if (l.with === id) {
      await store.remove(p, LETTER, l.id);
      if (starred.has(l.id)) {
        await store.remove(p, STAR, l.id);
      }
    }
  }
  for (const r of await delivered(p)) {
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

/**
 * Thrown when an address kept here belongs to another account than before (V3 Phase
 * 54): the person decides before anything is sent.
 */
export class AddressTaken extends Error {
  constructor(contact) {
    super(takenText(contact));
    this.contact = contact;
  }
}

/** What the hub's refusal of a letter (to someone of `hub`) says to the person. */
function refusal(status, code, message, retryAfter, hub = null) {
  const said = hub && elsewhere.refusal(code, hub);
  if (said) {
    return said;
  }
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
    case "gone":
      return "They are no longer here: the account was deleted.";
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
 * account `p`: `{ kind, id, address, name, key: { generation, public } }`, of another hub
 * with `hub` and `hub_account`. The key is
 * judged against the pin (a person's `contact`, a library's `pin`); a change throws
 * KeyChanged, an address that went to another account AddressTaken.
 */
export async function find(p, text, { needKey = true } = {}) {
  let parsed;
  try {
    parsed = await elsewhere.read(text.trim());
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
    return placeAt({ kind: "library", id: pin.id, address: elsewhere.address(parsed.hub, parsed.handle), full: parsed.full, name: "", key: { generation: keys.generation, public: keys.mail } }, parsed.hub, pin.value.library);
  }
  const { hub } = parsed;
  const address = hub ? parsed.full : parsed.full.split("@")[0];
  const response = await store.api("lookup", store.json("POST", { address }), p.token);
  if (response.status === 410) {
    throw new NotSent(`${parsed.full} is no longer here: the account or its library was deleted.`, "gone");
  }
  if (response.status === 404) {
    throw new NotSent(`No one has the address ${parsed.full}.`, "no_such_address");
  }
  if (!response.ok) {
    const body = await response.json().catch(() => ({}));
    const refused = new NotSent(elsewhere.refusal(body.error, hub) || body.message || `The hub refused the look-up (${response.status}).`, body.error);
    refused.retryAfter = Number(response.headers.get("Retry-After")) || 0;
    throw refused;
  }
  const found = await response.json();
  if (found.kind !== "person" || typeof found.account !== "string") {
    throw new NotSent(`${parsed.full} is not a person's address.`, "address");
  }
  const id = await elsewhere.key(hub, found.account);
  const contact = placeAt((await contactOf(p, id)) || newContact(id, "person", "", ""), hub, found.account);
  contact.address = elsewhere.address(hub, found.address);
  contact.library = await elsewhere.key(hub, found.library);
  const answer = (key) => placeAt({
    kind: "person", id, address: contact.address, full: parsed.full, name: key ? contact.name || "" : "", key,
  }, hub, found.account);
  await claimCurrent(p, contact);
  if (contact.instead_of && !found.mail) {
    await keepContact(p, contact);
    throw new AddressTaken(contact);
  }
  if (!found.mail) {
    if (!needKey) {
      return answer(null);
    }
    throw new NotSent(`${parsed.full} cannot receive letters yet.`, "no_mail_key");
  }
  const key = { generation: found.mail.generation, public: found.mail.public };
  if (!knows(contact, key.public)) {
    if ((contact.keys || []).length) {
      throw new KeyChanged(`The keys of ${parsed.full} changed. It may be a new start of their account, or someone posing as them.`, contact, key);
    }
    accept(contact, key);
  }
  await keepContact(p, contact);
  if (contact.instead_of) {
    throw new AddressTaken(contact);
  }
  return answer(key);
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
 * Refuses the letter object `letter` before anything is kept or sent when it is larger
 * sealed than this hub takes (`[mail] max_letter_bytes`; not known yet: the hub says).
 */
async function checkFits(letter) {
  const max = Number(page.maxLetterBytes) || 0;
  if (max && (await account.wasm()).sealedMailBytes(JSON.stringify(letter)) > max) {
    throw new NotSent("This letter is too long for this hub: shorten it.", "long");
  }
}

/**
 * Writes the letter `text` from account `p` to `to` (`{ kind, id, address, key? }`,
 * as `find` gives it or a conversation's contact), answering `replyTo` (a letter id)
 * if given: kept here first, then sent. Throws NotSent or KeyChanged; the letter then
 * stays here as not sent (Send again). AddressTaken comes before anything is kept.
 */
export async function write(p, to, text, { replyTo = null, quote = null, attachments = [] } = {}) {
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
    attachments, reply_to: replyTo, quote: replyTo && quote ? String(quote).slice(0, MAX_QUOTE_CHARS) : "",
    state: "sending", read: true, updated_at: nowS(),
  };
  await checkFits(letterOf(value));
  const contact = (await contactOf(p, to.id)) || newContact(to.id, to.kind, to.address, to.library || "");
  if (contact.instead_of) {
    throw new AddressTaken(contact);
  }
  placeAt(contact, to.hub, to.hub_account);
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
  if (contact && contact.instead_of) {
    throw new AddressTaken(contact);
  }
  const library = contact && contact.kind === "library";
  let key = await pinnedKey(p, value.with);
  if (!key) {
    throw new NotSent("Their key is not known here: write to them from New letter.", "keys");
  }
  const letter = letterOf(value);
  const { id: to, hub } = party(contact);
  let me;
  try {
    me = await elsewhere.me(p, hub);
  } catch (e) {
    throw new NotSent(e instanceof TypeError || e instanceof store.Unreachable ? "The hub cannot be reached: the letter waits here (Send again)." : e.message, "offline", value);
  }
  for (let attempt = 0; attempt < 2; attempt++) {
    const seed = await seedOf(p.personal);
    let data;
    try {
      data = wasm.sealMail(seed, c.unbase64url(key.public), key.generation, me.id, value.with, JSON.stringify(letter), random(32), me.between);
    } catch (e) {
      throw new NotSent(e && e.message === "text" ? "This letter is too long." : "This letter cannot be sealed.", "letter");
    } finally {
      seed.fill(0);
    }
    const body = {
      to, hub, library, id: value.letter, generation: key.generation,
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
        const found = await find(p, contact.address);
        if (found.id !== value.with) {
          throw new NotSent(refusal(0, "gone"), "gone");
        }
        key = found.key;
      } catch (e) {
        if (e instanceof AddressTaken || e.code === "gone") {
          // Deleted meanwhile (their address may be someone else's already): the
          // letter is not for a new holder.
          value.state = "failed";
          value.error = "gone";
          value.updated_at = nowS();
          await store.write(p, LETTER, value.id, value);
          throw new NotSent(refusal(0, "gone"), "gone", value);
        }
        e.letter = value;
        throw e;
      }
      continue;
    }
    // Without an answer of the other hub the letter may have arrived; what this hub
    // refuses then changes nothing about that.
    if (answer.error === "peer_unreachable" || (value.error === "peer_unreachable" && elsewhere.saysNothing(answer.error))) {
      value.state = "sending";
      value.error = "peer_unreachable";
    } else {
      value.state = "failed";
      value.error = answer.error || String(response.status);
    }
    value.updated_at = nowS();
    await store.write(p, LETTER, value.id, value);
    const retry = Number(response.headers.get("Retry-After")) || 0;
    throw new NotSent(refusal(response.status, answer.error, answer.message, retry, hub), answer.error, value);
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
    const said = body.hub && elsewhere.refusal(answer.error, body.hub);
    throw new NotSent(said || answer.message || `The hub refused it (${response.status}).`, answer.error);
  }
}

/** Sets who may write to account `p`: `library` or `contacts`. */
export function setMailFrom(p, mailFrom) {
  return post(p, "mail/settings", { mail_from: mailFrom }, "PUT");
}

/** Allows, disallows, blocks or unblocks (`action`) the account `id` of `hub` (undefined: of this one). */
export function setPerson(p, action, { id, hub }) {
  return post(p, `mail/${action}`, { account: id, hub });
}

// ---- Group conversations (V3 Phase 53.1) ----
//
// A group is letters to several people of this hub, not an object on the hub
// (shelfgauge_core::group): every member gets a sealed copy of their own, with the
// group's id, the version of its list and, in some letters, a mark inside. The list
// (the name, the starter, the members with their addresses and mail keys) is the
// starter's alone: a device takes a newer version only from the starter it joined,
// so a group is kept by (id, starter) as a personal record `group` (its `key`, 32 hex
// digits, is also its conversation's id in `#with=`). Joining registers a pass with
// the hub (made from the group's secret and one's public id); group letters go by
// the members' passes, invites as ordinary letters. Never passed to sgLog: the
// secret, a pass, the list, the name.

/** The marks a group letter may carry (shelfgauge_core::group). */
const MARK = { invite: "invite", joined: "joined", declined: "declined", list: "list", left: "left", removed: "removed" };
// The most bytes of a letter that carries the list besides it (text, quote and
// attachments: shelfgauge_core::group::MAX_LIST_TEXT_BYTES), and of a group's name.
const MAX_LIST_TEXT_BYTES = 8000;
const MAX_GROUP_NAME_CHARS = 80;
// Automatic lists (the current one to a member who wrote under an older one, by the
// starter's device): at most this many a day, of all groups.
const MAX_AUTO_LISTS = 10;

/** The key of the group `id` started by `starter`: SHA-256 of `starter:id`, 16 bytes in hex. */
async function groupKeyOf(id, starter) {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`${starter}:${id}`));
  return c.hex(new Uint8Array(digest).slice(0, 16));
}

/** Every group of account `p`, by key. */
async function groups(p) {
  const list = await store.records(p, GROUP).catch(() => []);
  return new Map(list.map((r) => [r.id, r.value]));
}

async function keepGroup(p, g) {
  g.updated_at = nowS();
  await store.write(p, GROUP, g.key, g);
}

/**
 * Keeps group `g` while its letter goes to `ids`: only whether they are invited is this
 * letter's to say. What changed meanwhile here or in another tab (who joined, a newer
 * list) stays, and `g` follows it.
 */
async function keepSent(p, g, ids) {
  const kept = await store.get(p, GROUP, g.key).catch(() => null);
  if (kept && kept.version >= g.version) {
    const uninvited = Object.assign({}, kept.uninvited);
    for (const id of ids) {
      delete uninvited[id];
      if (memberOf(kept, id) && g.uninvited && id in g.uninvited) {
        uninvited[id] = g.uninvited[id];
      }
    }
    Object.assign(g, kept, { uninvited, key_changed: Object.assign({}, kept.key_changed, g.key_changed) });
  }
  await keepGroup(p, g);
}

/** This account's address on the hub, `name.handle`, normalized as a list keeps it. */
async function myAddress(p) {
  const wasm = await account.wasm();
  const parsed = JSON.parse(wasm.parseAddress(`${p.name}.${p.handle}`, account.hubName()));
  return `${parsed.name}.${parsed.handle}`;
}

/**
 * Refuses a group letter's text before anything changes: the bounds of every letter,
 * and with the list (`withList`) the group's own (shelfgauge_core::group).
 */
function checkGroupText(text, withList) {
  const clean = String(text || "").trim();
  if ([...clean].length > MAX_TEXT_CHARS || new TextEncoder().encode(clean).length > MAX_TEXT_BYTES) {
    throw new NotSent(`A letter has at most ${MAX_TEXT_CHARS} characters (fewer in some scripts): shorten it.`, "long");
  }
  if (withList && new TextEncoder().encode(clean).length > MAX_LIST_TEXT_BYTES) {
    throw new NotSent("A letter that starts a group or invites someone has at most about 8000 bytes of text: shorten it.", "long");
  }
  return clean;
}

/** The group's name from a letter's text: its first line, at most 80 characters. */
export function groupName(text) {
  const first = String(text || "").split("\n").map((l) => l.trim()).find(Boolean) || "";
  return [...first].slice(0, MAX_GROUP_NAME_CHARS).join("") || "A group";
}

/** The member `id` of group `g`, or null. */
function memberOf(g, id) {
  return (g.members || []).find((m) => m.account === id) || null;
}

/**
 * The state of member `id` of `g` as this device knows it: `starter`, `joined`,
 * `invited` (awaited), `uninvited` (on the list, but the invitation was not sent yet:
 * only the starter knows), `declined` or `left`; null if not on the list.
 */
export function memberState(g, id) {
  if (!memberOf(g, id)) {
    return null;
  }
  if (id === g.starter) {
    return (g.seen || {})[id] === MARK.left ? "left" : "starter";
  }
  return (g.seen || {})[id] || ((g.uninvited || {})[id] ? "uninvited" : "invited");
}

/** Whom a group letter of `g` goes to from `p`: the list but oneself, those who left and those not invited yet. */
function recipients(p, g) {
  return (g.members || []).filter((m) => m.account !== p.account && !["left", "declined", "uninvited"].includes(memberState(g, m.account)));
}

/** The letters' share of a group's bound when they carry the list (text, quote, attachments). */
function listContentBytes(value) {
  const enc = new TextEncoder();
  return enc.encode(value.text || "").length + enc.encode(value.quote || "").length
    + (value.attachments || []).reduce((n, a) => n + enc.encode(JSON.stringify(a)).length, 0);
}

/** The `group` field of a letter of `g` with `mark`; the list from its starter only. */
function envelopeOf(p, g, mark = null) {
  const field = { id: g.id, version: g.version };
  if (mark) {
    field.mark = mark;
  }
  if (mark === MARK.invite) {
    field.secret = g.secret;
  }
  if (g.starter === p.account && [MARK.invite, MARK.list, MARK.removed].includes(mark)) {
    field.list = { name: g.name, starter: g.starter, members: g.members };
  }
  return field;
}

/**
 * The key to seal a copy for member `m` with (decision 15): the one pinned for them
 * wins; else the list's, pinned now. A difference is noted in `g.key_changed` (the
 * members' list warns).
 */
async function memberKey(p, g, m) {
  const pinned = await pinnedKey(p, m.account);
  if (pinned) {
    g.key_changed = g.key_changed || {};
    if (pinned.public !== m.mail.public) {
      g.key_changed[m.account] = true;
    } else {
      delete g.key_changed[m.account];
    }
    return pinned;
  }
  const contact = (await contactOf(p, m.account)) || newContact(m.account, "person", m.address, "");
  contact.address = contact.address || m.address;
  accept(contact, m.mail);
  await keepContact(p, contact);
  return m.mail;
}

/** Seals letter object `letter` from `p` to `to` (a public id) with `key`. */
async function sealFor(p, key, to, letter) {
  const wasm = await account.wasm();
  const seed = await seedOf(p.personal);
  try {
    return wasm.sealMail(seed, c.unbase64url(key.public), key.generation, p.account, to, JSON.stringify(letter), random(32));
  } catch (e) {
    throw new NotSent(e && e.message === "text" ? "This letter is too long." : "This letter cannot be sealed.", "letter");
  } finally {
    seed.fill(0);
  }
}

/** The letter object of record `value` (written here) as sealed. */
function letterOf(value) {
  const letter = {
    id: value.letter, at: value.at, from: { name: value.name }, text: value.text,
    attachments: value.attachments || [],
  };
  if (value.reply_to) {
    letter.reply_to = value.reply_to;
    if (value.quote) {
      letter.quote = value.quote;
    }
  }
  if (value.envelope) {
    letter.group = value.envelope;
  }
  return letter;
}

/**
 * The current key of account `id` from the hub (`POST /api/lookup {account}`), judged
 * against the pin: `{ key }`, or `{ error }` (`keys_changed`, or `later` when the hub
 * does not say now, e.g. too many look-ups).
 */
async function freshKey(p, id) {
  const response = await store.api("lookup", store.json("POST", { account: id }), p.token).catch(() => null);
  if (!response || !response.ok) {
    return { error: response && [404, 410].includes(response.status) ? "gone" : "later" };
  }
  const found = await response.json().catch(() => ({}));
  if (!found.mail) {
    return { error: "no_mail_key" };
  }
  const key = { generation: found.mail.generation, public: found.mail.public };
  const contact = (await contactOf(p, id)) || newContact(id, "person", found.address, found.library);
  if (!knows(contact, key.public)) {
    if ((contact.keys || []).length) {
      return { error: "keys_changed" };
    }
    accept(contact, key);
    await keepContact(p, contact);
  }
  return { key };
}

/** Why a copy was not delivered, in words. */
export function copyRefusal(code) {
  switch (code) {
    case "keys_changed":
      return "their keys changed (open a letter from them to decide)";
    case "offline":
      return "the hub could not be reached";
    case "later":
      return "the hub did not give their new key now";
    case "not_allowed":
      return "they take no letters from you";
    case "no_mail_key":
      return "they cannot receive letters yet";
    default: {
      const said = refusal(0, code, "").replace(/\.$/, "");
      return said.charAt(0).toLowerCase() + said.slice(1);
    }
  }
}

/** The refusals after which the hub takes no more letters from this account for now. */
const LIMITS = ["mail_limit", "rate_limited"];

/**
 * Whether the copy of group letter `value` for `id` is still to be sent: not one that
 * arrived or was not wanted, nor an invitation another letter has brought since, or to
 * someone taken off the list.
 */
function owed(g, value, id) {
  const said = (value.copies || {})[id];
  if (["sent", "absent"].includes(said)) {
    return false;
  }
  return value.mark !== MARK.invite || (Boolean(memberOf(g, id)) && (g.uninvited || {})[id] !== false);
}

/**
 * Sends the group letter `value` (an `out:` record of group `g`, written here) to
 * the members it has not reached yet: invites, and removals of people who have not
 * joined (`value.invite_to`), one by one as ordinary letters, the rest in one request by their passes. A member who has not
 * joined, or left, refuses by the pass: no error (`absent`). Each copy's outcome goes
 * into `value.copies`; the record is kept after each invite and at the end. At the
 * day's limit the invites stop: the rest wait for Send again (V3 Phase 56.12).
 * Returns it.
 */
export async function sendGroup(p, g, value) {
  if (!p.personal) {
    throw new NotSent("This device does not hold your personal key: write from one that does.", "personal");
  }
  const wasm = await account.wasm();
  value.copies = value.copies || {};
  // Until the end: a page closed meanwhile leaves the letter to be sent again.
  value.state = "sending";
  const open = (id) => owed(g, value, id);
  const invited = value.mark === MARK.invite;
  const currentLetter = () => {
    if (value.envelope && value.envelope.list && value.version !== g.version && !value.extra?.length && memberOf(g, p.account)) {
      // The list changed since: the current one, or whoever gets it would join under
      // an old list.
      value.envelope = envelopeOf(p, g, value.mark);
      value.version = g.version;
    }
    return letterOf(value);
  };
  const letter = currentLetter();
  const targets = (value.to || []).map((id) => memberOf(g, id) || (value.extra || []).find((m) => m.account === id)).filter((m) => m && open(m.account));
  // People of one's own library first: they never count as new correspondents.
  const outside = (m) => !m.address.endsWith(`.${p.handle}`);
  const invites = targets.filter((m) => (value.invite_to || []).includes(m.account)).sort((a, b) => outside(a) - outside(b));
  const byPass = targets.filter((m) => !(value.invite_to || []).includes(m.account));
  let offline = false;
  // The rest waits: the day's limit is reached, or the hub is away.
  let stopped = "";
  for (const m of invites) {
    if (stopped || offline) {
      value.copies[m.account] = stopped || "offline";
      continue;
    }
    if (invited && !memberOf(g, m.account)) {
      continue; // Taken off the list while the others were invited.
    }
    let key = await memberKey(p, g, m);
    for (let attempt = 0; attempt < 2; attempt++) {
      const data = await sealFor(p, key, m.account, currentLetter());
      let response;
      try {
        response = await store.api("mail", store.json("POST", {
          to: m.account, library: false, id: value.letter, generation: key.generation,
          from_generation: p.personal.key_id, data: c.base64url(data),
        }), p.token);
      } catch (e) {
        offline = true;
        value.copies[m.account] = "offline";
        break;
      }
      if (response.ok) {
        value.copies[m.account] = "sent";
        break;
      }
      const answer = await response.json().catch(() => ({}));
      if (answer.error === "stale_keys" && attempt === 0) {
        const fresh = await freshKey(p, m.account);
        if (fresh.key) {
          key = fresh.key;
          continue;
        }
        value.copies[m.account] = fresh.error;
        break;
      }
      value.copies[m.account] = answer.error || String(response.status);
      if (LIMITS.includes(value.copies[m.account])) {
        const wait = Number(response.headers.get("Retry-After")) || 0;
        value.retry_at = wait ? nowS() + wait : 0;
        stopped = value.copies[m.account];
      }
      break;
    }
    // Kept after each one: a closed page forgets nobody who got it, and nobody who did not.
    if (invited && value.copies[m.account] === "sent") {
      g.uninvited = Object.assign({}, g.uninvited, { [m.account]: false });
    } else if (invited && value.copies[m.account] === "offline" && g.uninvited) {
      // It may have arrived.
      delete g.uninvited[m.account];
    }
    if (invites.length > 1) {
      await store.write(p, LETTER, value.id, value);
      await keepSent(p, g, invited ? value.to : []);
    }
  }
  let pending = byPass;
  for (let attempt = 0; attempt < 2 && pending.length && !offline; attempt++) {
    const keys = new Map();
    const copies = [];
    for (const m of pending) {
      const key = keys.get(m.account) || await memberKey(p, g, m);
      keys.set(m.account, key);
      copies.push({
        to: m.account, generation: key.generation, pass: wasm.groupPass(g.secret, m.account),
        data: c.base64url(await sealFor(p, key, m.account, letter)),
      });
    }
    let response;
    try {
      response = await store.api("mail/group", store.json("POST", {
        id: value.letter, from_generation: p.personal.key_id, copies,
      }), p.token);
    } catch (e) {
      offline = true;
      pending.forEach((m) => { value.copies[m.account] = "offline"; });
      break;
    }
    if (!response.ok) {
      const answer = await response.json().catch(() => ({}));
      pending.forEach((m) => { value.copies[m.account] = answer.error || String(response.status); });
      break;
    }
    const answer = await response.json().catch(() => ({ copies: [] }));
    const again = [];
    for (const copy of answer.copies || []) {
      if (copy.delivered_at) {
        value.copies[copy.to] = "sent";
      } else if (copy.error === "not_allowed") {
        value.copies[copy.to] = "absent";
      } else if (copy.error === "stale_keys" && attempt === 0) {
        // Their key changed: looked up by their id alone, and judged (decision 15).
        const fresh = await freshKey(p, copy.to);
        const m = pending.find((x) => x.account === copy.to);
        if (fresh.key && m) {
          const contact = await contactOf(p, copy.to);
          if (contact) {
            await keepContact(p, accept(contact, fresh.key));
          }
          again.push(m);
        } else {
          value.copies[copy.to] = fresh.error || "refused";
        }
      } else {
        value.copies[copy.to] = copy.error || "refused";
      }
    }
    pending = again;
  }
  const failed = Object.keys(value.copies).some(open);
  value.state = failed ? "failed" : "sent";
  value.sent_at = value.sent_at || nowS();
  value.updated_at = nowS();
  await store.write(p, LETTER, value.id, value);
  await keepSent(p, g, invited ? value.to : []);
  store.push(p).catch(() => {});
  return value;
}

/**
 * Writes a letter of group `g` from `p`: `text` with `mark` (and the list, from the
 * starter, for a list, an invite or a removal) to `to` (public ids; all recipients by
 * default). `invite_to` are sent the invite as ordinary letters; `extra` are members
 * no longer on the list (a removed person). Kept here first, then sent.
 */
async function writeGroup(p, g, text, { mark = null, to = null, invite_to = [], extra = [], event = "", quiet = false, replyTo = null, quote = null } = {}) {
  const clean = checkGroupText(text, false);
  const letter = c.base64url(random(16));
  const id = letterId("out", g.key, letter);
  const value = {
    id, dir: "out", with: g.key, group: g.key, letter, at: nowS(), name: await myName(p), text: clean,
    attachments: [], reply_to: replyTo, quote: replyTo && quote ? String(quote).slice(0, MAX_QUOTE_CHARS) : "",
    envelope: envelopeOf(p, g, mark), mark, event, quiet,
    to: to || recipients(p, g).map((m) => m.account), invite_to, extra,
    copies: {}, state: "sending", read: true, version: g.version, updated_at: nowS(),
  };
  if (value.envelope.list && listContentBytes(value) > MAX_LIST_TEXT_BYTES) {
    throw new NotSent("A letter that changes the group has at most about 8000 bytes of text: shorten it.", "long");
  }
  await checkFits(letterOf(value));
  await store.write(p, LETTER, id, value);
  if (!value.to.length) {
    value.state = "sent";
    value.updated_at = nowS();
    await store.write(p, LETTER, id, value);
    await keepGroup(p, g);
    return value;
  }
  return sendGroup(p, g, value);
}

/**
 * Refuses a letter of `g` with `mark` and its list as it will be when it is larger than
 * the hub takes: asked before the group is made or changed.
 */
async function checkList(p, g, text, mark = MARK.invite) {
  await checkFits({
    id: c.base64url(random(16)), at: nowS(), from: { name: await myName(p) }, text,
    group: envelopeOf(p, g, mark),
  });
}

/**
 * Marks `ids` of group `g` as not invited yet: `uninvited` says true until their invite
 * is sent, false after; nothing when that is not known (the answer was lost, or a group
 * kept by an older app).
 */
function markUninvited(g, ids) {
  g.uninvited = Object.assign(g.uninvited || {}, Object.fromEntries(ids.map((id) => [id, true])));
}

/** Registers (or revokes, `revoke`) account `p`'s pass of group `g` with the hub. */
async function pass(p, g, revoke = false) {
  const wasm = await account.wasm();
  const response = await store.api(revoke ? "mail/pass/revoke" : "mail/pass",
    store.json("POST", { pass: wasm.groupPass(g.secret, p.account) }), p.token);
  if (!response.ok) {
    const answer = await response.json().catch(() => ({}));
    if (answer.error === "quota_exceeded") {
      throw new NotSent("You are in as many groups as the hub allows: leave one first.", answer.error);
    }
    throw new NotSent(answer.message || `The hub refused it (${response.status}).`, answer.error);
  }
}

// People looked up for a group in this page: `{ at, found }` by account and address.
const lookedUp = new Map();

/**
 * Looks up the people `texts` (addresses) for a group of `p`: persons of this hub
 * only, always with their library (`@olga.mylib`). `{ account, address, mail }` each.
 */
async function membersFor(p, texts) {
  const out = [];
  const wanted = texts.map((raw) => raw.trim()).filter(Boolean);
  for (const [n, text] of wanted.entries()) {
    const bare = text.replace(/^@/, "");
    if (!bare.includes(".") && !bare.includes("@")) {
      throw new NotSent(`${text} is a library's address: write a person with their library (such as @name.${bare}) instead.`, "address");
    }
    if ((await elsewhere.read(text).catch(() => ({}))).hub) {
      throw new NotSent(`${text} is on another hub: a group is of people of this hub.`, "other_hub");
    }
    // Kept for an hour in this page: the hub counts look-ups, so asking again after a
    // typo or at the limit goes on from here.
    const key = `${p.account}:${bare.toLowerCase()}`;
    let found = (lookedUp.get(key) || {}).found;
    if (!found || nowS() - lookedUp.get(key).at > 3600) {
      try {
        found = await find(p, text);
      } catch (e) {
        if (e instanceof NotSent && e.code === "rate_limited") {
          const minutes = Math.max(1, Math.ceil((e.retryAfter || 3600) / 60));
          throw new NotSent(`${n} of ${wanted.length} addresses are looked up; the hub answers more in about ${minutes} minutes. Leave this page open and send again then: it goes on from there.`, e.code);
        }
        throw e;
      }
      lookedUp.set(key, { at: nowS(), found });
    }
    if (found.kind !== "person") {
      throw new NotSent(`${found.full} is a library: a library cannot be a member of a group.`, "address");
    }
    if (found.id === p.account || out.some((m) => m.account === found.id)) {
      continue;
    }
    out.push({ account: found.id, address: found.address, mail: found.key });
  }
  return out;
}

/** The most members of a group on this hub, the starter included (`[mail] group_members`). */
function groupMembers() {
  return Number(page.groupMembers) || 20;
}

/**
 * Starts a group of `p` with the people at `addresses` (two or more): its name is
 * the first line of `text`; the invite (the text, the secret, the list) goes to each
 * as an ordinary letter. Returns the group record.
 */
export async function startGroup(p, addresses, text) {
  if (!p.personal) {
    throw new NotSent("This device does not hold your personal key: write from one that does.", "personal");
  }
  const clean = checkGroupText(text, true);
  if (!clean) {
    throw new NotSent("Write something first: its first line names the group.", "empty");
  }
  const asked = new Set(addresses.map((a) => a.trim().replace(/^@/, "").toLowerCase()).filter(Boolean));
  asked.delete(`${p.name}.${p.handle}`);
  if (asked.size + 1 > groupMembers()) {
    // Before anyone is looked up: the look-ups are counted.
    throw new NotSent(`A group has at most ${groupMembers()} people, you included.`, "address");
  }
  const others = await membersFor(p, addresses);
  if (others.length < 1) {
    throw new NotSent("Give the addresses of the others, separated by commas.", "address");
  }
  if (others.length + 1 > groupMembers()) {
    throw new NotSent(`A group has at most ${groupMembers()} people, you included.`, "address");
  }
  const wasm = await account.wasm();
  const seed = await seedOf(p.personal);
  const mine = { generation: p.personal.key_id, public: c.base64url(wasm.mailPublic(seed)) };
  seed.fill(0);
  const id = c.base64url(random(16));
  const g = {
    key: await groupKeyOf(id, p.account), id, starter: p.account, secret: wasm.groupSecret(random(32)),
    version: 1, name: groupName(clean), state: "joined", seen: {},
    members: [{ account: p.account, address: await myAddress(p), mail: mine }, ...others],
  };
  await checkList(p, g, clean);
  await pass(p, g);
  const ids = others.map((m) => m.account);
  markUninvited(g, ids);
  await keepGroup(p, g);
  await writeGroup(p, g, clean, { mark: MARK.invite, to: ids, invite_to: ids });
  return g;
}

/** **Join** an invite of group `key`, with an optional reply `text`. */
export async function joinGroup(p, key, text = "") {
  const g = (await groups(p)).get(key);
  if (!g || g.state !== "invited") {
    return null;
  }
  await pass(p, g);
  g.state = "joined";
  g.seen = Object.assign(g.seen || {}, { [p.account]: MARK.joined });
  await keepGroup(p, g);
  await writeGroup(p, g, text, { mark: MARK.joined, event: "You joined" });
  return g;
}

/** **Decline** an invite of group `key`: the starter is told. */
export async function declineGroup(p, key) {
  const g = (await groups(p)).get(key);
  if (!g || g.state !== "invited") {
    return null;
  }
  // The starter's pass takes it (the starter registered it at the start).
  g.state = "declined";
  await keepGroup(p, g);
  await writeGroup(p, g, "", { mark: MARK.declined, to: [g.starter], event: "You declined" });
  return g;
}

/** **Leave** group `key`: "left" to the others, then the pass revoked. */
export async function leaveGroup(p, key) {
  const g = (await groups(p)).get(key);
  if (!g || g.state !== "joined") {
    return null;
  }
  await writeGroup(p, g, "", { mark: MARK.left, event: "You left" }).catch(() => null);
  await pass(p, g, true).catch(() => null);
  g.state = "left";
  await keepGroup(p, g);
  return g;
}

/** The starter's new version of `g`'s list: `change(g)` edits it, the version goes up. */
function nextVersion(g, change) {
  change(g);
  g.version += 1;
  return g;
}

/** The starter invites the people at `addresses` into group `key`, with `text`. */
export async function inviteToGroup(p, key, addresses, text = "") {
  const g = (await groups(p)).get(key);
  if (!g || g.starter !== p.account || g.state !== "joined") {
    throw new NotSent("Only the group's starter invites.", "starter");
  }
  checkGroupText(text || g.name, true);
  // Someone who left or declined comes back only by a new invitation; someone not
  // invited yet is invited now.
  const back = (m) => ["left", "declined", "uninvited"].includes(memberState(g, m.account));
  const fresh = (await membersFor(p, addresses)).filter((m) => !memberOf(g, m.account) || back(m));
  if (!fresh.length) {
    throw new NotSent("They are on the list already.", "address");
  }
  const added = fresh.filter((m) => !memberOf(g, m.account)).length;
  if (g.members.length + added > groupMembers()) {
    throw new NotSent(`A group has at most ${groupMembers()} people, you included.`, "address");
  }
  const before = recipients(p, g).map((m) => m.account);
  nextVersion(g, (x) => {
    const ids = new Set(fresh.map((m) => m.account));
    // Their key as looked up (within the hour, judged against the pin); a newer one is
    // asked for when the hub refuses it.
    x.members = [...x.members.filter((m) => !ids.has(m.account)), ...fresh];
    for (const m of fresh) {
      delete (x.seen || {})[m.account];
    }
  });
  await checkList(p, g, text || g.name);
  markUninvited(g, fresh.map((m) => m.account));
  await keepGroup(p, g);
  const names = fresh.map((m) => `@${m.address}`).join(", ");
  // The others get the new list first: the invites may use up the day's letters, and
  // without the list what the new people write stays hidden from them.
  const list = await writeGroup(p, g, "", { mark: MARK.list, to: before, quiet: true });
  if (list.state === "failed") {
    // Not quiet then: shown with Send again.
    list.event = "The new list of people";
    await store.write(p, LETTER, list.id, list);
  }
  return writeGroup(p, g, text || g.name, { mark: MARK.invite, to: fresh.map((m) => m.account), invite_to: fresh.map((m) => m.account), event: `You invited ${names}` });
}

/** The starter takes the members `ids` off group `key`'s list, by one new list. */
export async function removeFromGroup(p, key, ids) {
  const g = (await groups(p)).get(key);
  const gone = g ? ids.filter((id) => id !== p.account).map((id) => memberOf(g, id)).filter(Boolean) : [];
  if (!gone.length || g.starter !== p.account) {
    return null;
  }
  if (g.members.length - gone.length < 2) {
    throw new NotSent("A group has at least two people: leave it instead.", "group");
  }
  // Someone who has not joined has no pass: told by an ordinary letter, as invited.
  const invited = gone.filter((m) => memberState(g, m.account) === "invited").map((m) => m.account);
  const unknown = new Set(gone.filter((m) => memberState(g, m.account) === "uninvited").map((m) => m.account));
  nextVersion(g, (x) => {
    x.members = x.members.filter((y) => !gone.includes(y));
    for (const m of gone) {
      delete (x.uninvited || {})[m.account];
    }
  });
  await keepGroup(p, g);
  // The removed people are told too, so their devices stop writing to the group; not
  // those the invitation never reached, who know nothing of it.
  const told = gone.filter((m) => !unknown.has(m.account));
  return writeGroup(p, g, "", {
    mark: MARK.removed, to: [...recipients(p, g), ...told].map((y) => y.account), invite_to: invited, extra: told,
    event: `You removed ${gone.map((y) => `@${y.address}`).join(", ")}`,
  });
}

/** The starter renames group `key`. */
export async function renameGroup(p, key, name) {
  const g = (await groups(p)).get(key);
  const clean = groupName(name);
  if (!g || g.starter !== p.account || clean === g.name) {
    return null;
  }
  nextVersion(g, (x) => {
    x.name = clean;
  });
  await checkList(p, g, "", MARK.list);
  await keepGroup(p, g);
  return writeGroup(p, g, "", { mark: MARK.list, event: `You renamed the group to ${clean}` });
}

/** A letter of group `key` from `p`. */
export async function writeToGroup(p, key, text, { replyTo = null, quote = null } = {}) {
  const g = (await groups(p)).get(key);
  if (!g || g.state !== "joined") {
    throw new NotSent("You are not in this group.", "group");
  }
  if (!String(text || "").trim()) {
    throw new NotSent("Write something first.", "empty");
  }
  return writeGroup(p, g, text, { replyTo, quote });
}

/** Members' names in a list change from `before` to `after` (address lists), in words. */
function listChange(who, before, after) {
  const was = new Set(before.members.map((m) => m.account));
  const now = new Set(after.members.map((m) => m.account));
  const added = after.members.filter((m) => !was.has(m.account)).map((m) => `@${m.address}`);
  const gone = before.members.filter((m) => !now.has(m.account)).map((m) => `@${m.address}`);
  const parts = [];
  if (added.length) {
    parts.push(`${who} invited ${added.join(", ")}`);
  }
  if (gone.length) {
    parts.push(`${who} removed ${gone.join(", ")}`);
  }
  if (before.name !== after.name) {
    parts.push(`${who} renamed the group to ${after.name}`);
  }
  return parts.join("; ");
}

/**
 * What a group letter (`letter`, opened, from the stamp's sender) does here, in
 * `absorb`: `{ fields }` for the `letter` record (its conversation, mark, version, an
 * event line, or `waiting` while it is under a newer list than this device holds),
 * or `{ drop: true }` (not of a group this account is in, or from someone not on its
 * list: hidden). The group record changes with it.
 */
async function groupLetterIn(p, stamp, letter, known, behind) {
  const field = letter.group;
  const sender = stamp.sender;
  if (stamp.kind !== "person" || typeof field.id !== "string") {
    return { drop: true };
  }
  const version = Number(field.version) || 0;
  const mark = typeof field.mark === "string" ? field.mark : null;
  const who = `@${stamp.address}`;
  if (field.list && typeof field.list === "object") {
    // The core opened it only from the list's starter: this sender.
    const key = await groupKeyOf(field.id, sender);
    const list = field.list;
    const meIn = (list.members || []).some((m) => m.account === p.account);
    let g = known.get(key) || null;
    if (mark === MARK.invite && meIn && (!g || ["declined", "left", "removed"].includes(g.state) || (g.state === "invited" && version > g.version))) {
      g = {
        key, id: field.id, starter: sender, secret: field.secret, version, name: list.name,
        members: list.members, state: "invited", seen: {}, invite: letterId("in", sender, letter.id),
      };
      await keepGroup(p, g);
      known.set(key, g);
      return { fields: { with: key, group: key, mark, version, event: `${who} invited you` } };
    }
    if (!g) {
      return { drop: true };
    }
    let event = "";
    if (version > g.version) {
      event = listChange(who, g, list);
      g.version = version;
      g.name = list.name;
      g.members = list.members;
      if (!meIn) {
        g.state = "removed";
        event = `${who} removed you`;
        // The pass opens nothing any more: taken off the hub.
        await pass(p, g, true).catch(() => null);
      }
      await keepGroup(p, g);
      await settleWaiting(p, g);
    }
    return { fields: { with: key, group: key, mark, version, event, quiet: !event && !String(letter.text || "").trim() } };
  }
  // A letter of a member: the group by its id with the sender on the list (the newest).
  const mine = [...known.values()].filter((g) => g.id === field.id && ["joined", "invited"].includes(g.state));
  const g = mine.find((x) => memberOf(x, sender)) || mine.find((x) => x.version < version) || null;
  if (!g) {
    return { drop: true };
  }
  // As kept now: invitations may be going out in this page or another tab.
  Object.assign(g, await store.get(p, GROUP, g.key).catch(() => null));
  if (version > g.version) {
    return { fields: { with: g.key, group: g.key, mark, version, waiting: true } };
  }
  if (!memberOf(g, sender)) {
    return { drop: true };
  }
  g.seen = g.seen || {};
  let event = "";
  if (mark === MARK.joined) {
    g.seen[sender] = MARK.joined;
    event = `${who} joined`;
  } else if (mark === MARK.left) {
    g.seen[sender] = MARK.left;
    event = `${who} left`;
  } else if (mark === MARK.declined) {
    g.seen[sender] = MARK.declined;
    event = `${who} declined`;
  } else if (!g.seen[sender]) {
    g.seen[sender] = MARK.joined;
  }
  await keepGroup(p, g);
  if (version < g.version && g.starter === p.account) {
    behind.set(g.key, (behind.get(g.key) || new Set()).add(sender));
  }
  return { fields: { with: g.key, group: g.key, mark, version, event } };
}

/**
 * The letters of group `g` that waited for a newer list: shown once `g` holds their
 * version, if the writer is on its list; deleted otherwise (hidden).
 */
async function settleWaiting(p, g) {
  for (const l of await letters(p)) {
    if (l.group !== g.key || !l.waiting || l.version > g.version) {
      continue;
    }
    if (memberOf(g, l.from)) {
      delete l.waiting;
      // Its mark counts now, as when it came.
      const said = { [MARK.joined]: "joined", [MARK.left]: "left", [MARK.declined]: "declined" }[l.mark];
      if (said) {
        g.seen = Object.assign(g.seen || {}, { [l.from]: l.mark });
        l.event = `@${l.from_address} ${said}`;
      } else if (!(g.seen || {})[l.from]) {
        g.seen = Object.assign(g.seen || {}, { [l.from]: MARK.joined });
      }
      l.updated_at = nowS();
      await store.write(p, LETTER, l.id, l);
    } else {
      await store.remove(p, LETTER, l.id);
    }
  }
  await keepGroup(p, g);
}

/**
 * The starter's current list to the members `ids`, who wrote under an older one
 * (decision 16), in one letter: at most one per member and version, and MAX_AUTO_LISTS
 * letters a day of all groups; the rest wait for a later letter of theirs, as does who
 * it did not reach. The letter's id comes from the group, the version and the members,
 * so another device of the starter writes nothing twice.
 */
async function autoList(p, g, ids) {
  g.sent_lists = g.sent_lists || {};
  const to = ids.filter((id) => memberOf(g, id) && (g.sent_lists[id] || 0) < g.version && memberState(g, id) !== "left").sort();
  if (!to.length) {
    return;
  }
  const day = new Date().toISOString().slice(0, 10);
  const counter = `shelfgauge-mail-auto-${p.account}`;
  let used = { day, n: 0 };
  try {
    const kept = JSON.parse(localStorage.getItem(counter) || "null");
    if (kept && kept.day === day) {
      used = kept;
    }
  } catch (e) {
    // Counted from here.
  }
  if (used.n >= MAX_AUTO_LISTS) {
    return;
  }
  used.n += 1;
  try {
    localStorage.setItem(counter, JSON.stringify(used));
  } catch (e) {
    // Not remembered.
  }
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`list:${g.id}:${g.version}:${to.join(":")}`));
  const letter = c.base64url(new Uint8Array(digest).slice(0, 16));
  const value = {
    id: letterId("out", g.key, letter), dir: "out", with: g.key, group: g.key, letter, at: nowS(),
    name: await myName(p), text: "", attachments: [], envelope: envelopeOf(p, g, MARK.list), mark: MARK.list,
    event: "", quiet: true, to, invite_to: [], extra: [], copies: {}, state: "sending", read: true,
    version: g.version, updated_at: nowS(),
  };
  await store.write(p, LETTER, value.id, value);
  await sendGroup(p, g, value);
  g.sent_lists = g.sent_lists || {};
  for (const id of to) {
    if (!owed(g, value, id)) {
      g.sent_lists[id] = value.version;
    }
  }
  await keepGroup(p, g);
}

// ---- The page `/mail` (V3 Phase 53.2: the reader's layout) ----
//
// templates/hub/mail.html: the conversations in the sidebar (tabs Direct, Saved and
// the search results), the open conversation as a column of letters in the reader's
// font, size and width (theme.js keeps them, the same as for books), the running head
// (who) and the status line (which letter, its date, letters waiting to be sent) in
// focus mode. reader.js does not run here: the tabs, focus mode, the keys and the Aa
// panel are this module's. Letters are opened once per page load and kept in memory
// (`page.letters`); drawn again from there.

let ui = null;
// A line shown once above the column at its next drawing.
let flash = "";

// The order of letters in a conversation (Aa): "old" (oldest first) or "new".
const ORDER_KEY = "shelfgauge-mail-order";
// The sidebar's tab of this tab of the browser.
const TAB_KEY = "shelfgauge-mail-tab";
// The search waits this long after the last key.
const FIND_DEBOUNCE_MS = 250;
// Search results listed per conversation at most.
const FIND_PER_CONVERSATION = 50;

// The page's state: the account, what is kept here (opened once), the search.
const page = {
  p: null,
  letters: [],
  contacts: new Map(),
  stars: new Set(),
  conversations: [],
  // Group conversations (V3 Phase 53.1): the `group` records by key, and as shown.
  groups: new Map(),
  groupConvs: [],
  // The group whose people the Groups tab shows in place of its list (its key).
  members: null,
  // The Direct tab shows People in place of its list.
  people: false,
  // The accounts blocked on the hub, once known.
  blocked: new Set(),
  // The most members of a group on this hub (`[mail] group_members`), once known.
  groupMembers: null,
  // The largest sealed letter this hub takes (`[mail] max_letter_bytes`), once known.
  maxLetterBytes: null,
  mailFrom: null,
  find: "",
  // Letters being written, kept across drawings: by conversation id, `new` for New
  // letter (`{ to, text }`).
  drafts: new Map(),
  // What the column shows (conversation, letter, New letter): scrolled only when it
  // changes, so a drawing keeps the reader's place.
  shown: null,
};

function localGet(key) {
  try {
    return localStorage.getItem(key);
  } catch (e) {
    return null;
  }
}

function localSet(key, value) {
  try {
    if (value === null) {
      localStorage.removeItem(key);
    } else {
      localStorage.setItem(key, value);
    }
  } catch (e) {
    // Not remembered.
  }
}

function sessionGet(key) {
  try {
    return sessionStorage.getItem(key);
  } catch (e) {
    return null;
  }
}

function sessionSet(key, value) {
  try {
    sessionStorage.setItem(key, value);
  } catch (e) {
    // Not remembered.
  }
}

function newestFirst() {
  // Oldest first unless Newest first was chosen in Aa (2026-12-25, the user's choice).
  return localGet(ORDER_KEY) === "new";
}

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

/** A contact's full address. */
function fullOf(contact) {
  if (contact && contact.kind === "group") {
    return contact.name;
  }
  if (contact && contact.hub) {
    return contact.address;
  }
  return contact && contact.address ? `${contact.address}@${account.hubName()}` : "someone";
}

/** A contact's name, or its address for a library or someone not named yet. */
function nameOf(contact) {
  return contact.kind !== "library" && contact.name ? contact.name : fullOf(contact);
}

/** The name and address of a contact (S18: the address always beside the name). */
function who(contact) {
  const el = ui.el;
  if (contact.kind === "group") {
    return [el("strong", {}, contact.name), " ", el("span", { class: "muted" }, `· ${contact.count} people`)];
  }
  const name = contact.kind === "library" ? "" : contact.name;
  return name
    ? [el("strong", {}, name), " ", el("span", { class: "muted" }, `<${fullOf(contact)}>`)]
    : [el("strong", {}, fullOf(contact))];
}

/** The same in one line of text (the running head). */
function whoText(contact) {
  if (contact.kind === "group") {
    return `${contact.name} · ${contact.count} people`;
  }
  const name = contact.kind === "library" ? "" : contact.name;
  return name ? `${name} <${fullOf(contact)}>` : fullOf(contact);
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

// ---- Search on this device ----

/**
 * `text` folded for the search (lower case, accents dropped) with, for each code unit
 * of the folded text, the index in `text` it came from (to mark the hits).
 */
export function fold(text) {
  let out = "";
  const map = [];
  let i = 0;
  for (const ch of String(text)) {
    const f = ch.normalize("NFD").replace(/\p{M}/gu, "").toLowerCase();
    for (let k = 0; k < f.length; k++) {
      map.push(i);
    }
    out += f;
    i += ch.length;
  }
  map.push(i);
  return { text: out, map };
}

/** The words of a search, folded (empty: no search). */
export function findWords(raw) {
  return fold(raw).text.split(/\s+/).filter(Boolean).slice(0, 16);
}

/**
 * The hits of every word of `words` in `text` as `[start, end]` ranges of `text`,
 * sorted and merged; null unless every word is in it (words in any order).
 */
export function hits(text, words) {
  if (!words.length) {
    return null;
  }
  const folded = fold(text);
  const ranges = [];
  for (const w of words) {
    let at = folded.text.indexOf(w);
    if (at < 0) {
      return null;
    }
    while (at >= 0) {
      ranges.push([folded.map[at], folded.map[at + w.length]]);
      at = folded.text.indexOf(w, at + w.length);
    }
  }
  ranges.sort((a, b) => a[0] - b[0]);
  const merged = [];
  for (const r of ranges) {
    const last = merged[merged.length - 1];
    if (last && r[0] <= last[1]) {
      last[1] = Math.max(last[1], r[1]);
    } else {
      merged.push([...r]);
    }
  }
  return merged;
}

/** `text` as nodes with the `ranges` marked (text only, never markup). */
function marked(text, ranges) {
  const el = ui.el;
  if (!ranges || !ranges.length) {
    return [text];
  }
  const nodes = [];
  let at = 0;
  for (const [start, end] of ranges) {
    if (start > at) {
      nodes.push(text.slice(at, start));
    }
    nodes.push(el("mark", { class: "find-hit" }, text.slice(start, end)));
    at = end;
  }
  if (at < text.length) {
    nodes.push(text.slice(at));
  }
  return nodes;
}

/** A short piece of `text` around its first hit. */
function snippet(text, ranges, room = 60) {
  const start = ranges && ranges.length ? ranges[0][0] : 0;
  const from = Math.max(0, start - room);
  const to = Math.min(text.length, start + room * 2);
  // Line breaks as spaces, one for one, so the hits keep their places (CSS folds runs).
  const piece = text.slice(from, to).replace(/\s/g, " ");
  const inside = (ranges || [])
    .filter(([a, b]) => a >= from && b <= to)
    .map(([a, b]) => [a - from, b - from]);
  return { prefix: from > 0 ? "…" : "", piece, ranges: inside, suffix: to < text.length ? "…" : "" };
}

// ---- What is kept here ----

/** Reads the letters, contacts and stars of the account once (opened here). */
async function load() {
  const p = page.p;
  const [list, known, starred] = await Promise.all([letters(p), contacts(p), stars(p)]);
  page.letters = list;
  page.contacts = known;
  page.stars = starred;
  page.groups = await groups(p);
  page.access = new Map((await access.all(p).catch(() => [])).map((v) => [v.library, v]));
  regroup();
}

function regroup() {
  page.conversations = byConversation(page.letters, page.contacts);
  page.groupConvs = groupConversations(page.letters, page.groups);
}

function conversationOf(id) {
  return groupConvOf(id) || page.conversations.find((x) => x.contact.account === id)
    || { contact: page.contacts.get(id) || newContact(id, "person", "", ""), letters: [], unread: 0 };
}

/** What the fragment asks for: `{ with, letter }`, `{ write: true }`, or `{}`. */
function wanted() {
  const hash = location.hash;
  if (hash === "#new") {
    return { write: true };
  }
  const m = /^#with=([0-9a-f]{32})(?:&l=([A-Za-z0-9:_-]{1,200}))?$/.exec(hash);
  return m ? { with: m[1], letter: m[2] || null } : {};
}

function letterHref(l) {
  return `#with=${l.with}&l=${l.id}`;
}

// ---- The column ----

function letterNode(l, contact, words) {
  const el = ui.el;
  const p = page.p;
  const mine = l.dir === "out";
  const starred = page.stars.has(l.id);
  const from = mine ? "You" : writerOf(l, contact);
  // The letter's actions behind ⋯: Reply (a letter in), Star or Unstar, Delete (later
  // Copy, Send in a letter). A starred letter also shows a star button beside ⋯ (CSS)
  // that unstars it.
  const summary = el("summary", { class: "icon-button", title: "More", "aria-label": "More actions for this letter" });
  summary.append(icon("more"));
  // The text selected in this letter when ⋯ is pressed: what Reply quotes.
  let picked = "";
  summary.addEventListener("pointerdown", () => {
    picked = selectedIn(node);
  });
  const starItem = el("button", { type: "button", class: "letter-star" });
  starItem.append(icon("star", "icon star"), el("span", { class: "menu-label" }, starred ? "Unstar" : "Star"));
  const remove = el("button", { type: "button", class: "letter-delete" });
  remove.append(icon("delete"), el("span", { class: "menu-label" }, "Delete"));
  const items = [starItem, remove];
  // Reply on every letter the other side has (one's own too: a P.S.), never on one
  // not sent.
  if (!mine || l.state === "sent") {
    const replyItem = el("button", { type: "button", class: "letter-reply" });
    replyItem.append(icon("edit"), el("span", { class: "menu-label" }, "Reply"));
    replyItem.addEventListener("click", () => {
      const quote = selectedIn(node) || picked;
      more.open = false;
      openReply(l, quote);
    });
    items.unshift(replyItem);
  }
  const more = el("details", { class: "list-more letter-more" }, summary, el("div", { class: "menu" }, ...items));
  starItem.addEventListener("click", () => {
    more.open = false;
    toggleStar(l.id).catch((e) => console.error(e));
  });
  const mark = el("button", { type: "button", class: "icon-button letter-starred", title: "Starred: press to unstar", "aria-label": "Unstar this letter" });
  mark.append(icon("star", "icon star"));
  mark.addEventListener("click", () => toggleStar(l.id).catch((e) => console.error(e)));
  // Written by a program on an event (V3 Phase 55): said only of a library's letter,
  // the only one that may be.
  const auto = !mine && contact.kind === "library" && l.auto;
  const head = el("header", { class: "mail-letter-head" },
    el("strong", {}, from), " ", el("span", { class: "muted", title: when(l.at) }, `· ${timeOf(l.at)}`));
  if (!mine && contact.kind === "library" && l.name) {
    head.append(" ", el("span", { class: "muted" }, auto ? "· automatic letter" : `· signed ${l.name}`));
  }
  if (!mine && l.group && l.from_address && l.name) {
    head.append(" ", el("span", { class: "muted" }, `<@${l.from_address}>`));
  }
  head.append(el("span", { class: "letter-tools" }, mark, more));
  const node = el("section", {
    class: `mail-letter ${mine ? "out" : "in"}${starred ? " starred" : ""}${!mine && !l.read ? " unread" : ""}`,
    "data-id": l.id,
    tabindex: "-1",
    "aria-label": `${mine ? "Your letter" : `${auto ? "An automatic letter" : "A letter"} from ${from}`}, ${when(l.at)}`,
  }, head);
  // A change of the group (joined, left, invited, removed, renamed): a line of its own.
  if (l.event) {
    node.classList.add("mail-event-letter");
    node.append(el("p", { class: "mail-event" }, l.event));
  }
  // A quote of the letter it answers (a reply from a letter's ⋯ → Reply): above the
  // text, a link to that letter here (words only when it is gone).
  if (l.quote) {
    const answered = l.reply_to ? page.letters.find((x) => x.with === l.with && x.letter === l.reply_to) : null;
    const said = answered ? `${writerOf(answered, contact)} wrote on ${when(answered.at)}:` : "From an earlier letter:";
    node.append(el("blockquote", { class: "mail-quote" },
      answered ? el("a", { class: "mail-quote-from", href: letterHref(answered) }, said) : el("span", { class: "mail-quote-from" }, said),
      el("p", {}, l.quote)));
  }
  const text = String(l.text || "");
  if (text) {
    const body = el("div", { class: "mail-letter-text" });
    const all = hits(text, words);
    // Paragraphs at blank lines; a single line break stays one (CSS `pre-line`).
    let at = 0;
    for (const part of text.split(/(\n\s*\n)/)) {
      if (/^\n\s*\n$/.test(part) || !part) {
        at += part.length;
        continue;
      }
      const inside = (all || [])
        .filter(([a, b]) => a < at + part.length && b > at)
        .map(([a, b]) => [Math.max(a, at) - at, Math.min(b, at + part.length) - at]);
      body.append(el("p", {}, ...marked(part, inside)));
      at += part.length;
    }
    node.append(body);
  }
  for (const a of l.attachments || []) {
    node.append(el("p", { class: "muted mail-attachment" }, attachmentText(a)));
  }
  const status = el("span", { class: "muted", role: "status" });
  const actions = el("div", { class: "mail-letter-actions" });
  if (mine && l.group) {
    deliveryNodes(l, status, actions);
  } else if (mine && l.state !== "sent") {
    status.textContent = l.state === "failed" ? `Not sent: ${refusal(0, l.error, "", 0, contact.hub)}`
      : l.error ? `It is not known whether this letter arrived: the hub ${contact.hub} did not answer.` : "Not sent yet.";
    actions.append(button("Send again", async () => {
      const sent = await send(p, l).catch((e) => {
        if (e instanceof NotSent && e.kept) {
          Object.assign(l, e.kept);
        }
        throw e;
      });
      Object.assign(l, sent);
      draw();
    }, { status }));
  }
  remove.addEventListener("click", async () => {
    more.open = false;
    if (!confirm("Delete this letter here? The other side keeps their copy.")) {
      return;
    }
    try {
      await deleteLetter(p, l.id);
    } catch (e) {
      status.textContent = e && e.message ? e.message : String(e);
      return;
    }
    page.letters = page.letters.filter((x) => x.id !== l.id);
    page.stars.delete(l.id);
    regroup();
    draw();
  });
  if (actions.childNodes.length) {
    node.append(actions);
  }
  node.append(status);
  return node;
}

/** The icon `#i-<name>` (`cls` its classes). */
function icon(name, cls = "icon") {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", cls);
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", `#i-${name}`);
  svg.append(use);
  return svg;
}

/**
 * The form to write `to` (a conversation's contact), or to look someone up. What is
 * typed is kept in `page.drafts` until it is sent, so a drawing never loses it; a
 * reply's draft also holds the letter it answers and its quote (`reply_to`, `quote`,
 * set by openReply).
 */
function writeForm({ to = null, done }) {
  const el = ui.el;
  const p = page.p;
  const draftKey = to ? to.id : "new";
  const draft = page.drafts.get(draftKey) || { to: "", text: "" };
  const status = el("p", { role: "status", class: "muted" });
  const text = el("textarea", { rows: "5", name: "text", maxlength: String(MAX_TEXT_CHARS), "aria-label": to ? "Reply" : "Your letter" });
  text.value = draft.text;
  const fields = [];
  let address = null;
  if (!to) {
    address = el("input", { type: "text", name: "to", autocomplete: "off", spellcheck: "false", autocapitalize: "none", placeholder: "olga.smiths", id: "hub-mail-to" });
    address.value = draft.to;
    fields.push(el("label", { for: "hub-mail-to" }, "To"), address);
  }
  const keep = () => {
    draft.to = address ? address.value : "";
    draft.text = text.value;
    if (draft.to || draft.text || draft.reply_to) {
      page.drafts.set(draftKey, draft);
    } else {
      page.drafts.delete(draftKey);
    }
  };
  text.addEventListener("input", keep);
  if (address) {
    address.addEventListener("input", keep);
  }
  const sent = () => {
    text.value = "";
    if (address) {
      address.value = "";
    }
    page.drafts.delete(draftKey);
  };
  let submit;
  let form;
  if (to) {
    // The reply panel: one line that grows with the text, Send on its right; the
    // panel keeps above a phone's keyboard (alignReply). Ctrl+Enter sends.
    text.rows = 1;
    text.placeholder = "Write a reply…";
    // An icon alone; dimmed and off while there is nothing to send.
    submit = el("button", { type: "submit", class: "primary mail-send", title: "Send (Ctrl+Enter)", "aria-label": "Send" }, icon("send"));
    form = el("form", { class: "hub-mail-form" }, el("div", { class: "mail-compose" }, text, submit), status);
    const grow = () => {
      text.style.height = "auto";
      text.style.height = `${text.scrollHeight + text.offsetHeight - text.clientHeight}px`;
      if (!form.classList.contains("sending")) {
        submit.disabled = !text.value.trim();
      }
      alignReply();
    };
    text.addEventListener("input", grow);
    // The keyboard slides in after the focus: the panel follows it as it settles,
    // even where the browser sends no visualViewport resize.
    text.addEventListener("focus", () => {
      for (const ms of [0, 150, 350, 700]) {
        setTimeout(alignReply, ms);
      }
    });
    text.addEventListener("keydown", (event) => {
      if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
        event.preventDefault();
        if (!submit.disabled) {
          form.requestSubmit();
        }
      }
    });
    requestAnimationFrame(grow);
  } else {
    submit = el("button", { type: "submit", class: "primary" }, "Send");
    form = el("form", { class: "hub-mail-form" }, ...fields, text, submit, status);
  }
  const kept = async (letter) => {
    const at = page.letters.findIndex((x) => x.id === letter.id);
    if (at >= 0) {
      page.letters[at] = letter;
    } else {
      page.letters.push(letter);
    }
    page.contacts = await contacts(p);
    regroup();
  };
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    submit.disabled = true;
    form.classList.add("sending");
    status.textContent = "Sending…";
    let target = to;
    try {
      if (to && to.kind === "group") {
        // A letter to the group; one that starts with a person's address not in it
        // asks the starter whether to invite them.
        const g = page.groups.get(to.id);
        const asked = inviteAsked(g, text.value, p.account);
        if (asked && confirm(`Invite @${asked}?`)) {
          await inviteToGroup(p, to.id, [asked], text.value);
        } else {
          await writeToGroup(p, to.id, text.value, { replyTo: draft.reply_to || null, quote: draft.quote || null });
        }
        status.textContent = "";
        sent();
        await load();
        done(to.id);
        return;
      }
      const several = address ? address.value.split(",").map((x) => x.trim()).filter(Boolean) : [];
      if (several.length > 1) {
        // Several addresses: a group, named by the letter's first line.
        const g = await startGroup(p, several, text.value);
        status.textContent = "";
        sent();
        await load();
        showTab("groups");
        done(g.key);
        return;
      }
      if (!target) {
        target = await find(p, address.value);
      }
      const letter = await write(p, target, text.value, { replyTo: draft.reply_to || null, quote: draft.quote || null });
      status.textContent = "";
      sent();
      await kept(letter);
      const outside = target.kind === "person" && target.address && (target.hub || !target.address.endsWith(`.${p.handle}`));
      const mode = outside ? (page.mailFrom || ((await settings(p).catch(() => null)) || {}).mail_from) : null;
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
              await kept(await send(p, e.letter));
              status.textContent = "";
              sent();
              done(e.letter.with);
            } else {
              form.requestSubmit();
            }
          }, { status }));
      } else if (e instanceof AddressTaken) {
        status.replaceChildren(...holderQuestion(p, e, () => form.requestSubmit(), status));
      } else if (e instanceof NotSent && e.kept) {
        // Kept here as not sent: shown in the conversation with Send again.
        flash = e.message;
        sent();
        status.textContent = "";
        await kept(e.kept);
        done(e.kept.with);
      } else {
        status.textContent = e && e.message ? e.message : String(e);
      }
    } finally {
      form.classList.remove("sending");
      // The reply's Send stays off while its field is empty (as after sending).
      submit.disabled = Boolean(to) && !text.value.trim();
    }
  });
  return form;
}

/** The question of an AddressTaken `e`: Continue accepts the new holder, then `again()`. */
function holderQuestion(p, e, again, status) {
  return [ui.el("span", {}, `${e.message} Continue only if you mean the new person. `),
    button("Continue", async () => {
      await acceptHolder(p, e.contact.account);
      await again();
    }, { status })];
}

/** Opens conversation `id` (a letter of it: `letter`) through the fragment. */
function openConversation(id, letter = null) {
  const hash = letter ? `#with=${id}&l=${letter}` : `#with=${id}`;
  if (location.hash === hash) {
    draw();
  } else {
    location.hash = hash;
  }
}

/** The column's notices: the line kept for this drawing, a device without the key. */
function notices() {
  const el = ui.el;
  const nodes = [];
  if (flash) {
    nodes.push(el("div", { class: "notice hub-notice", role: "status" }, el("span", {}, flash)));
    flash = "";
  }
  if (!page.p.personal) {
    nodes.push(el("p", { class: "hint" }, "This device does not hold your personal key: your letters are on your other devices."));
  }
  return nodes;
}

function newLetterNodes() {
  const el = ui.el;
  return [
    el("h1", { class: "mail-with" }, "New letter"),
    ...notices(),
    el("div", { class: "hub-mail-new" },
      writeForm({ done: (id) => openConversation(id) }),
      el("p", { class: "hint" }, "To a person, as name.library; to a library, its address. Someone of another hub with it, as name.library@hub. Several people of this hub, their addresses separated by commas, make a group: the letter's first line is its name. The hub, and the other hub of a letter that goes there, sees who writes to whom and when, never what is written.")),
  ];
}

function conversationNodes(conv) {
  const el = ui.el;
  const p = page.p;
  const open = conv.contact.account;
  const nodes = [el("h1", { class: "mail-with" }, ...who(conv.contact)), ...notices()];
  if (conv.contact.former) {
    nodes.push(el("div", { class: "notice hub-notice", role: "status" },
      el("span", {}, `This person is no longer here: ${fullOf(conv.contact)} is someone else now.`)));
  }
  if (conv.contact.instead_of) {
    nodes.push(el("div", { class: "notice error", role: "alert" },
      el("span", {}, `${takenText(conv.contact)} Continue only if you mean the new person.`),
      button("Continue", async () => {
        await acceptHolder(p, open);
        await load();
        draw();
      })));
  }
  if (conv.contact.pending) {
    nodes.push(el("div", { class: "notice error", role: "alert" },
      el("span", {}, `The keys of ${fullOf(conv.contact)} changed: their new letters wait. It may be a new start of their account, or someone posing as them. Continue only if you trust it, e.g. they told you so.`),
      button("Continue", async () => {
        await trustKey(p, open);
        await absorb(p);
        await load();
        draw();
      }),
      button("Delete their new letters", async () => {
        for (const r of await delivered(p)) {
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
        await load();
        draw();
      })));
  }
  // A line with the day before the first letter of each day (in either order).
  const letters = lettersNode(conv);
  const last = [...conv.letters].reverse().find((l) => l.dir === "in");
  nodes.push(letters);
  // What the library answered, from its sealed records: the letters only tell of it
  // (V3 Phase 55).
  const value = conv.contact.kind === "library" && page.access.get(open);
  if (value) {
    const name = value.name || fullOf(conv.contact);
    const line = el("p", { class: "hint mail-access" }, access.stateText(value, name));
    if (access.stateOf(value) === "granted") {
      line.append(" ", el("a", { href: access.otherCatalogUrl(value) }, "Open its catalog"));
    }
    nodes.push(line);
  }
  if (conv.contact.kind === "library" && !last) {
    nodes.push(el("p", { class: "hint" }, "The library replies here when it answers."));
  }
  return nodes;
}

// ---- Group conversations on the page (V3 Phase 53.1) ----

/** The group conversation of key `id` shown here, or null. */
function groupConvOf(id) {
  return (page.groupConvs || []).find((x) => x.contact.account === id) || null;
}

/** The address of member `id` of group `g` (or of a letter's extra), `@name.library`. */
function memberAddress(g, id, extra = []) {
  const m = memberOf(g, id) || extra.find((x) => x.account === id);
  return m ? `@${m.address}` : "someone";
}

/** A member's state in words. */
function stateText(state) {
  switch (state) {
    case "starter":
      return "started the group";
    case "joined":
      return "joined";
    case "declined":
      return "declined";
    case "left":
      return "left";
    case "uninvited":
      return "not invited yet";
    default:
      return "invited, not joined yet";
  }
}

/** The line of a group letter's delivery: who it did not reach and why, with Send again. */
function deliveryNodes(l, status, actions) {
  const g = page.groups.get(l.group);
  if (!g) {
    return;
  }
  const all = Object.entries(l.copies || {});
  const failed = all.filter(([id]) => owed(g, l, id));
  // Invitations the day's limit held back are one line, not a list of failures.
  const waiting = l.mark === MARK.invite ? failed.filter(([, s]) => LIMITS.includes(s)) : [];
  const others = failed.filter((entry) => !waiting.includes(entry));
  const refused = others.length
    ? `Not delivered to ${others.map(([id, s]) => `${memberAddress(g, id, l.extra || [])} (${copyRefusal(s)})`).join(", ")}.` : "";
  if (l.state === "sending" && !failed.length) {
    status.textContent = "Not sent yet.";
  } else if (waiting.length) {
    const hours = Math.max(1, Math.ceil(((l.retry_at || nowS() + 86400) - nowS()) / 3600));
    status.textContent = `${all.filter(([, s]) => s === "sent").length} of ${l.to.length} invited: the hub takes no more letters from you now. Invite the rest in about ${hours} ${hours === 1 ? "hour" : "hours"}. ${refused}`.trim();
  } else if (failed.length) {
    status.textContent = refused;
  } else {
    return;
  }
  actions.append(button(waiting.length && !others.length ? "Invite the rest" : "Send again", async () => {
    for (const [id] of failed) {
      delete l.copies[id];
    }
    // As kept now, not as this page drew it.
    const now = (await store.get(page.p, GROUP, g.key).catch(() => null)) || g;
    const sent = await sendGroup(page.p, now, l);
    page.groups.set(now.key, now);
    Object.assign(l, sent);
    regroup();
    draw();
  }, { status }));
}

/** The invite notice of group `g`: Join (with an optional reply) and Decline. */
function inviteNotice(g) {
  const el = ui.el;
  const p = page.p;
  const status = el("p", { class: "muted", role: "status" });
  const reply = el("textarea", { rows: "2", name: "join-reply", maxlength: String(MAX_TEXT_CHARS), placeholder: "A reply with your joining (optional)", "aria-label": "A reply with your joining" });
  return el("div", { class: "notice mail-invite", role: "region", "aria-label": "Invitation" },
    el("p", {}, `${memberAddress(g, g.starter)} invited you to this group of ${g.members.length} people. Join to write in it and get its letters; Decline tells ${memberAddress(g, g.starter)} alone.`),
    reply,
    el("div", { class: "mail-letter-actions" },
      button("Join", async () => {
        await joinGroup(p, g.key, reply.value);
        await load();
        draw();
      }, { cls: "primary", status }),
      button("Decline", async () => {
        if (!confirm(`Decline the invitation? ${memberAddress(g, g.starter)} is told.`)) {
          return;
        }
        await declineGroup(p, g.key);
        await load();
        draw();
      }, { status })),
    status);
}

/** Puts `items` into the list `ul`; the rows checked before stay checked. */
function fill(ul, items) {
  const before = new Set([...ul.querySelectorAll(".item-select:checked")].map((box) => box.closest("li").dataset.id));
  ul.replaceChildren(...items);
  for (const li of ul.querySelectorAll("li[data-id]")) {
    const box = li.querySelector(":scope > .item-select");
    if (box && before.has(li.dataset.id)) {
      box.checked = true;
    }
  }
}

/** This account is the starter of group `g` and in it: it invites, removes, renames. */
function startedHere(g) {
  return g.starter === page.p.account && g.state === "joined";
}

/** The members of `g` in the order shown: oneself, the starter, joined, invited, gone. */
function membersInOrder(g) {
  const rank = (m) => (m.account === page.p.account ? 0
    : { starter: 1, joined: 2, invited: 3, uninvited: 4 }[memberState(g, m.account)] || 5);
  return [...g.members].sort((a, b) => rank(a) - rank(b) || a.address.localeCompare(b.address));
}

/**
 * Makes the New letter one to `to` (addresses as typed). False if one is begun to
 * someone else and the person keeps it: it is never readdressed without asking.
 */
function beginLetter(to) {
  const draft = page.drafts.get("new");
  if (draft && (draft.text || "").trim() && draft.to !== to
    && !confirm(`You began a letter${draft.to ? ` to ${draft.to}` : ""}. Drop it and write to ${to}?`)) {
    return false;
  }
  if (!draft || draft.to !== to) {
    page.drafts.set("new", { to, text: "" });
  }
  return true;
}

/** On a phone the open sidebar gives way to what was chosen in it. */
function closeSidebarOnPhone() {
  if (phone() && document.body.classList.contains("sidebar-shown")) {
    document.body.classList.remove("sidebar-shown");
    document.querySelector(".sidebar-toggle")?.setAttribute("aria-expanded", "false");
  }
}

/**
 * Member `m` as a link, `lines` in it: opens the conversation with them, or New letter
 * to them if there is none.
 */
function memberLink(m, lines) {
  const el = ui.el;
  if (page.conversations.some((conv) => conv.contact.account === m.account)) {
    return el("a", { href: `#with=${m.account}`, title: "Open your letters with them" }, ...lines);
  }
  const a = el("a", { href: "#new", title: "Write them a letter" }, ...lines);
  a.addEventListener("click", (event) => {
    if (!beginLetter(m.address)) {
      event.preventDefault();
      event.stopPropagation();
      return;
    }
    if (wanted().write) {
      draw();
    }
  });
  return a;
}

/**
 * The Groups tab: the list of groups, or in its place the people of group
 * `page.members` (the toolbar's Members button, "5 people ›" over the letters), with
 * the starter's Invite. Remove, Rename and Leave are in the toolbar (`syncTools`).
 */
function drawMembers() {
  const el = ui.el;
  const p = page.p;
  const box = document.querySelector(".mail-members");
  const list = document.querySelector(".mail-groups");
  if (!box || !list) {
    return;
  }
  const conv = page.members ? groupConvOf(page.members) : null;
  page.members = conv ? page.members : null;
  box.hidden = !conv;
  list.hidden = Boolean(conv);
  if (!conv) {
    box.replaceChildren();
    delete box.dataset.id;
    return;
  }
  const g = conv.group;
  // Another group: nothing typed or checked for the one before is kept.
  if (box.dataset.id !== g.key) {
    box.replaceChildren();
    box.dataset.id = g.key;
  }
  const items = membersInOrder(g).map((m) => {
    const mine = m.account === p.account;
    const state = stateText(memberState(g, m.account));
    const said = !mine ? state : g.starter === p.account ? "you · started the group" : "you";
    // The whole row is the link's target, as in the other lists.
    const lines = [el("strong", {}, `@${m.address}`), el("span", { class: "conv-when" }, said)];
    const inner = mine ? el("span", { class: "member-name" }, ...lines) : memberLink(m, lines);
    const li = el("li", { class: "member-item", "data-id": m.account },
      ...(startedHere(g) && !mine ? itemCheckbox(`@${m.address}`) : []), inner);
    if ((g.key_changed || {})[m.account]) {
      li.append(el("span", { class: "badge badge-problem" }, icon("problem"), "keys differ from the list"));
    }
    return li;
  });
  let ul = box.querySelector(".mail-members-list");
  if (!ul) {
    ul = el("ul", { class: "annotation-links mail-members-list" });
    box.append(el("h3", { class: "list-title" }), ul);
  }
  box.querySelector(".list-title").textContent = whoText(conv.contact);
  fill(ul, items);
  const form = box.querySelector(".mail-members-invite");
  if (!startedHere(g)) {
    form?.remove();
  } else if (!form) {
    // Made once per group, so a drawing leaves what is being typed.
    ul.before(inviteForm(g.key));
  }
}

/** The starter's line over the members of group `key`: addresses and Invite. */
function inviteForm(key) {
  const el = ui.el;
  const status = el("p", { class: "muted", role: "status" });
  const field = el("input", { type: "text", name: "invite", autocomplete: "off", spellcheck: "false", autocapitalize: "none", placeholder: "juri.mylib, anna.smiths", "aria-label": "Invite people" });
  const invite = async () => {
    status.textContent = "";
    try {
      await inviteToGroup(page.p, key, field.value.split(","), "");
    } catch (e) {
      if (!(e instanceof AddressTaken)) {
        throw e;
      }
      status.replaceChildren(...holderQuestion(page.p, e, invite, status));
      return;
    }
    field.value = "";
    await load();
    draw();
  };
  const send = button("Invite", invite, { status });
  field.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      send.click();
    }
  });
  return el("div", { class: "mail-members-invite" }, field, send, status);
}

/** Shows the people of group `key` on the Groups tab; null: the list of groups again. */
function showMembers(key) {
  page.members = key;
  drawMembers();
  showTab("groups");
  document.getElementById("sidebar").scrollTop = 0;
}

/** Whether the sidebar is on the screen (not folded, not in focus mode). */
function sidebarVisible() {
  const sidebar = document.getElementById("sidebar");
  const r = sidebar.getBoundingClientRect();
  return r.width > 0 && r.right > 1 && getComputedStyle(sidebar).visibility !== "hidden";
}

/** "5 people ›" over the letters of group `g`: its members, in the sidebar. */
function peopleLine(g) {
  const b = ui.el("button", { type: "button", class: "mail-people", title: `Members of ${g.name}` }, `${g.members.length} people ›`);
  b.addEventListener("click", () => {
    showMembers(g.key);
    if (!sidebarVisible()) {
      document.querySelector(".sidebar-toggle")?.click();
    }
    document.querySelector(".list-members")?.focus({ preventScroll: true });
  });
  return b;
}

/** The column of group conversation `conv`. */
function groupNodes(conv) {
  const el = ui.el;
  const g = conv.group;
  const nodes = [el("h1", { class: "mail-with" }, el("strong", {}, g.name)), peopleLine(g), ...notices()];
  if (g.state === "invited") {
    nodes.push(inviteNotice(g));
  } else if (g.state === "left") {
    nodes.push(el("p", { class: "hint" }, "You left this group: its letters no longer come here."));
  } else if (g.state === "removed") {
    nodes.push(el("p", { class: "hint" }, `${memberAddress(g, g.starter)} removed you from this group: its letters no longer come here.`));
  } else if (g.state === "declined") {
    nodes.push(el("p", { class: "hint" }, "You declined this invitation."));
  }
  nodes.push(lettersNode(conv));
  return nodes;
}

/** The letters of `conv` as the column shows them, with the day's lines. */
function lettersNode(conv) {
  const el = ui.el;
  const words = findWords(page.find);
  const list = newestFirst() ? [...conv.letters].reverse() : conv.letters;
  const letters = el("div", { class: "mail-letters" });
  let shownDay = "";
  for (const l of list) {
    const day = dayOf(l.at);
    if (day !== shownDay) {
      shownDay = day;
      letters.append(el("div", { class: "mail-day", role: "separator", "aria-label": day }, el("span", {}, day)));
    }
    letters.append(letterNode(l, conv.contact, words));
  }
  return letters;
}

function drawGroups(current) {
  const el = ui.el;
  const ul = document.querySelector(".mail-groups");
  if (!ul) {
    return;
  }
  const items = [];
  for (const conv of page.groupConvs || []) {
    const id = conv.contact.account;
    const last = conv.letters.filter((l) => String(l.text || "").trim()).pop();
    const a = el("a", { href: `#with=${id}` }, el("span", { class: "conv-who" }, el("strong", {}, conv.group.name)));
    if (conv.unread) {
      a.append(" ", el("span", { class: "hub-badge", "aria-label": `${conv.unread} unread` }, String(conv.unread)));
    }
    if (conv.group.state === "invited") {
      a.append(" ", el("span", { class: "badge" }, icon("mail"), "invitation"));
    } else if (conv.group.state !== "joined") {
      a.append(" ", el("span", { class: "badge" }, conv.group.state));
    }
    if (last) {
      a.append(el("span", { class: "conv-last" }, `${last.dir === "out" ? "You" : (last.name || `@${last.from_address}`)}: ${(last.text || "").slice(0, 120)}`),
        el("span", { class: "conv-when" }, when(last.at)));
    }
    const li = el("li", { class: `conv-item${conv.unread ? " unread" : ""}${id === current ? " current" : ""}`, "data-id": id },
      ...itemCheckbox(conv.group.name), a);
    if (id === current) {
      a.setAttribute("aria-current", "page");
    }
    items.push(li);
  }
  if (!items.length) {
    items.push(el("li", { class: "hint" }, "No groups yet. A letter to several people, their addresses separated by commas, starts one."));
  }
  fill(ul, items);
  drawMembers();
}

/**
 * The group the letter `text` would invite to (the starter's question "Invite
 * @juri.mylib?"): the address it starts with when it is a person not in group `g`,
 * else null. `@juri` alone is plain text.
 */
export function inviteAsked(g, text, me) {
  if (!g || g.starter !== me) {
    return null;
  }
  const m = /^@([\p{L}\p{N}_-]+\.[\p{L}\p{N}_-]+)(?![\p{L}\p{N}_.@-])/u.exec(String(text || "").trim());
  if (!m) {
    return null;
  }
  const address = m[1].toLowerCase();
  return (g.members || []).some((x) => x.address === address) ? null : address;
}

// ---- The reply panel ----
//
// An open conversation has a reply line docked at the bottom over the column, as
// the reader's note panel: one field and Send, always there (`r` puts the caret in
// it, Esc takes it out). Its head ("Reply to …") shows only while it is in use: the
// field focused, or a text or a quote in it. A letter's ⋯ → Reply fills it with that
// letter's quote. What is typed is kept per conversation (`page.drafts`); sent, the
// line is empty again and the letter shows in the column. In focus mode it hides
// with the top bar, unless in use.
let replyPanel = null;

function closeReply() {
  if (!replyPanel) {
    return;
  }
  replyPanel.panel.remove();
  replyPanel = null;
  document.querySelector(".mail-column")?.style.removeProperty("padding-bottom");
}

/** The head and the focus-mode rule follow whether the line is in use. */
function syncReply() {
  if (!replyPanel) {
    return;
  }
  const { panel, id } = replyPanel;
  const field = panel.querySelector("textarea");
  const draft = page.drafts.get(id);
  const used = panel.contains(document.activeElement)
    || Boolean(field && field.value.trim())
    || Boolean(draft && draft.quote);
  panel.classList.toggle("active", used);
  alignReply();
}

/** Puts the panel under the column's text and leaves room for it below the letters. */
function alignReply() {
  if (!replyPanel) {
    return;
  }
  const { panel } = replyPanel;
  const text = document.querySelector(".mail-column .text");
  const column = document.querySelector(".mail-column");
  // Above a phone's keyboard: Chrome and Safari shrink only the visual viewport for
  // it, and a fixed panel keeps to the layout viewport's bottom (as reader.js
  // placeBar). The panel fits the visible height; its field then scrolls.
  const view = window.visualViewport;
  const lift = view ? Math.max(0, window.innerHeight - (view.offsetTop + view.height)) : 0;
  if (lift > 0) {
    panel.style.bottom = `${lift}px`;
    panel.style.maxHeight = `${Math.max(view.height - 16, 120)}px`;
  } else {
    panel.style.removeProperty("bottom");
    panel.style.removeProperty("max-height");
  }
  // While typing, the field is in view: a panel taller than its room scrolls to it.
  const field = panel.querySelector("textarea");
  if (field && document.activeElement === field && panel.scrollHeight > panel.clientHeight) {
    panel.scrollTop = panel.scrollHeight;
  }
  if (window.sgLog && view) {
    const box = panel.getBoundingClientRect();
    const f = field ? field.getBoundingClientRect() : null;
    window.sgLog("mail reply panel", {
      inner: window.innerHeight, view: Math.round(view.height), viewTop: Math.round(view.offsetTop),
      lift: Math.round(lift), top: Math.round(box.top), bottom: Math.round(box.bottom),
      scroll: [panel.scrollTop, panel.scrollHeight, panel.clientHeight],
      field: f && [Math.round(f.top), Math.round(f.bottom)],
      focused: document.activeElement === field, quote: !!panel.querySelector(".mail-quote"),
      css: getComputedStyle(panel).bottom,
    });
  }
  if (text && !phone()) {
    const rect = text.getBoundingClientRect();
    panel.style.left = `${Math.max(rect.left - 16, 8)}px`;
    panel.style.right = "auto";
    panel.style.width = `${Math.min(rect.width + 32, window.innerWidth - 16)}px`;
    panel.style.maxWidth = "none";
  } else {
    for (const name of ["left", "right", "width", "max-width"]) {
      panel.style.removeProperty(name);
    }
  }
  if (column) {
    column.style.paddingBottom = `${panel.getBoundingClientRect().height + 16}px`;
  }
  placeJump();
}

/** Puts the round button over the reply line (hidden or not), at the text's right edge. */
function placeJump() {
  const jump = document.querySelector(".mail-jump");
  const text = document.querySelector(".mail-column .text");
  if (!jump || !text) {
    return;
  }
  jump.style.right = `${Math.max(root.clientWidth - text.getBoundingClientRect().right, 8)}px`;
  if (replyPanel) {
    const { panel } = replyPanel;
    jump.style.bottom = `${parseFloat(getComputedStyle(panel).bottom) + panel.offsetHeight + 12}px`;
  } else {
    jump.style.removeProperty("bottom");
  }
}

/** Who wrote letter `l` of the conversation with `contact`: "You", or their name. */
function writerOf(l, contact) {
  if (l.dir !== "out" && l.group) {
    return l.name || `@${l.from_address || "someone"}`;
  }
  return l.dir === "out" ? "You" : (contact.kind === "library" ? fullOf(contact) : (l.name || nameOf(contact)));
}

/** The start of letter `l` quoted when nothing in it is selected: its first paragraph. */
export function quoteStart(text) {
  const first = String(text || "").split(/\n\s*\n/)[0].replace(/\s+/g, " ").trim();
  if (first.length <= QUOTE_START_CHARS) {
    return first;
  }
  const cut = first.slice(0, QUOTE_START_CHARS);
  const space = cut.lastIndexOf(" ");
  return `${(space > QUOTE_START_CHARS / 2 ? cut.slice(0, space) : cut).trimEnd()}…`;
}

/** The text selected inside the body of letter `node`, or "". */
function selectedIn(node) {
  const selection = window.getSelection();
  const body = node && node.querySelector(".mail-letter-text");
  if (!selection || selection.isCollapsed || !selection.rangeCount || !body) {
    return "";
  }
  const range = selection.getRangeAt(0);
  if (!body.contains(range.commonAncestorContainer)) {
    return "";
  }
  return selection.toString().trim().slice(0, MAX_QUOTE_CHARS);
}

/**
 * Builds the reply line for conversation `id`, from its draft (the text, the letter
 * it answers and its quote), in place of the one shown; `focus` puts the caret in it.
 */
function buildReply(id, { focus = false } = {}) {
  const el = ui.el;
  const conv = conversationOf(id);
  const draft = page.drafts.get(id) || { to: "", text: "" };
  const answering = draft.reply_to
    ? conv.letters.find((l) => l.letter === draft.reply_to) || null
    : null;
  closeReply();
  const label = el("span", { class: "note-label" }, `Reply to ${nameOf(conv.contact)}`);
  const head = el("div", { class: "note-head" }, label);
  if (answering) {
    head.append(el("span", { class: "muted" }, `to ${answering.dir === "out" ? "your" : "their"} letter of ${when(answering.at)}`));
  }
  // The quote, above the field; × sends the reply without it.
  let quoteBlock = null;
  if (draft.quote) {
    const drop = el("button", { type: "button", class: "icon-button mail-quote-drop", title: "Remove the quote", "aria-label": "Remove the quote" }, "×");
    quoteBlock = el("blockquote", { class: "mail-quote mail-quote-edit" },
      el("span", { class: "mail-quote-from" }, answering ? `${writerOf(answering, conv.contact)} wrote on ${when(answering.at)}:` : "Quoting:"),
      el("p", {}, draft.quote), drop);
    // Two lines of it at first (room above the keyboard); a tap shows all.
    quoteBlock.querySelector("p").addEventListener("click", (event) => {
      event.currentTarget.classList.toggle("open");
      alignReply();
    });
    drop.addEventListener("click", () => {
      delete draft.quote;
      quoteBlock.remove();
      form.querySelector("textarea").focus();
      syncReply();
    });
  }
  const form = writeForm({
    to: { kind: conv.contact.kind, id, address: conv.contact.address, library: conv.contact.library },
    done: () => {
      // Sent: the draft is gone; the column and an empty line are drawn again.
      closeReply();
      page.shown = null;
      openConversation(id);
    },
  });
  if (quoteBlock) {
    form.prepend(quoteBlock);
  }
  const panel = el("div", { class: "note-panel mail-reply", role: "region", "aria-label": label.textContent, tabindex: "-1", lang: "en" }, head, form);
  panel.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      // Out of the line; what is typed stays.
      event.preventDefault();
      event.stopPropagation();
      if (document.activeElement instanceof HTMLElement) {
        document.activeElement.blur();
      }
      syncReply();
    }
  });
  panel.addEventListener("focusin", () => syncReply());
  panel.addEventListener("focusout", (event) => {
    if (!panel.contains(event.relatedTarget)) {
      setTimeout(syncReply, 0);
    }
  });
  panel.addEventListener("input", () => syncReply());
  document.body.append(panel);
  replyPanel = { panel, id };
  syncReply();
  if ("ResizeObserver" in window) {
    new ResizeObserver(() => alignReply()).observe(panel);
  }
  if (focus) {
    const field = form.querySelector("textarea");
    field.focus({ preventScroll: true });
    field.setSelectionRange(field.value.length, field.value.length);
    // In use now, even where no focusin comes (a window not focused).
    syncReply();
  }
}

/** The reply line of the open conversation (`id`), or none without one. */
function dockReply(id) {
  if (!id) {
    closeReply();
  } else if (!replyPanel || replyPanel.id !== id) {
    buildReply(id);
  } else {
    syncReply();
  }
}

/**
 * Puts the caret in the reply line of the open conversation. With `to` (a letter's
 * ⋯ → Reply) the reply answers that letter and quotes `quote` (the selection in it,
 * or its start); without, the draft goes on as it was left.
 */
function openReply(to = null, quote = "") {
  const id = wanted().with;
  if (!id) {
    return;
  }
  if (to) {
    const draft = page.drafts.get(id) || { to: "", text: "" };
    draft.reply_to = to.letter;
    draft.quote = quote || quoteStart(to.text);
    page.drafts.set(id, draft);
  }
  if (to || !replyPanel || replyPanel.id !== id) {
    buildReply(id, { focus: true });
  } else {
    const field = replyPanel.panel.querySelector("textarea");
    field.focus({ preventScroll: true });
    field.setSelectionRange(field.value.length, field.value.length);
    syncReply();
  }
}

// ---- The sidebar ----

function itemCheckbox(label) {
  const el = ui.el;
  const box = el("input", { type: "checkbox", class: "item-select", "aria-label": `Select ${label}` });
  const mark = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  mark.setAttribute("class", "check-mark");
  mark.setAttribute("aria-hidden", "true");
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", "#i-check");
  mark.append(use);
  return [box, mark];
}

/**
 * Everyone account `me` had letters or a group with, by name: `{ contact, group }`
 * (`group`: the name of a group shared). A contact only looked up is not one, nor are
 * the others of a group not joined, nor the former holder of an address.
 */
export function peopleKnown(me, known, conversations, groups) {
  const people = new Map();
  const add = (contact, group) => {
    if (contact.account === me || !contact.address || contact.former) {
      return;
    }
    const entry = people.get(contact.account) || { contact, group: "" };
    entry.group = entry.group || group;
    people.set(contact.account, entry);
  };
  for (const conv of conversations) {
    add(conv.contact, "");
  }
  for (const contact of known.values()) {
    // Set by a letter, and kept when the letters are deleted.
    if (contact.last_at) {
      add(contact, "");
    }
  }
  for (const g of groups) {
    if (g.state === "invited" || g.state === "declined") {
      continue;
    }
    for (const m of g.members || []) {
      add(known.get(m.account) || newContact(m.account, "person", m.address, ""), g.name);
    }
  }
  const key = ({ contact }) => (contact.kind !== "library" && contact.name) || contact.address;
  return [...people.values()].sort((a, b) => key(a).localeCompare(key(b))
    || a.contact.address.localeCompare(b.contact.address));
}

/** The Direct tab: the conversations, or People in their place (`page.people`). */
function drawPeople() {
  const el = ui.el;
  const box = document.querySelector(".mail-known");
  const list = document.querySelector(".mail-conversations");
  if (!box || !list) {
    return;
  }
  box.hidden = !page.people;
  list.hidden = page.people;
  const ul = box.querySelector(".mail-known-list");
  if (!page.people) {
    ul.replaceChildren();
    return;
  }
  const items = peopleKnown(page.p.account, page.contacts, page.conversations, page.groups.values()).map(({ contact, group }) => {
    const id = contact.account;
    const conv = page.conversations.find((x) => x.contact.account === id);
    const last = conv && conv.letters[conv.letters.length - 1];
    const said = page.blocked.has(id) ? "blocked" : last ? when(last.at) : group || when(contact.last_at);
    // Boxes on those a letter to several can go to: not a library, nor someone blocked or
    // of another hub.
    const li = el("li", { "data-id": id, "data-address": contact.address },
      ...(contact.kind === "library" || contact.hub || page.blocked.has(id) ? [] : itemCheckbox(nameOf(contact))),
      memberLink(contact, [...who(contact), el("span", { class: "conv-when" }, said)]));
    if (contact.pending) {
      li.append(el("span", { class: "badge badge-problem" }, icon("problem"), "keys changed"));
    }
    return li;
  });
  fill(ul, items.length ? items
    : [el("li", { class: "hint" }, "No one yet: people are listed here once you have letters or a group with them.")]);
}

/** Shows People on the Direct tab (`on`), or the conversations again. */
function showPeople(on) {
  page.people = on;
  drawPeople();
  showTab("direct");
  document.getElementById("sidebar").scrollTop = 0;
}

/** The Direct tab is open and shows People. */
function peopleShown() {
  return page.people && activeTab() === "direct";
}

function drawDirect(current) {
  const el = ui.el;
  const ul = document.querySelector(".mail-conversations");
  if (!ul) {
    return;
  }
  const items = [];
  for (const conv of page.conversations) {
    const last = conv.letters[conv.letters.length - 1];
    const id = conv.contact.account;
    const a = el("a", { href: `#with=${id}` }, el("span", { class: "conv-who" }, ...who(conv.contact)));
    if (conv.unread) {
      a.append(" ", el("span", { class: "hub-badge", "aria-label": `${conv.unread} unread` }, String(conv.unread)));
    }
    if (conv.contact.pending) {
      a.append(" ", el("span", { class: "badge badge-problem" }, icon("problem"), "keys changed"));
    }
    if (last) {
      a.append(el("span", { class: "conv-last" }, `${last.dir === "out" ? "You: " : ""}${(last.text || "").slice(0, 120)}`),
        el("span", { class: "conv-when" }, when(last.at)));
    }
    const li = el("li", { class: `conv-item${conv.unread ? " unread" : ""}${id === current ? " current" : ""}`, "data-id": id },
      ...itemCheckbox(nameOf(conv.contact)), a);
    if (id === current) {
      a.setAttribute("aria-current", "page");
    }
    items.push(li);
  }
  if (!page.conversations.length) {
    items.push(el("li", { class: "hint" }, "No letters yet. Press the pen (or w) to write one."));
  }
  fill(ul, items);
  drawPeople();
}

function drawSaved() {
  const el = ui.el;
  const ul = document.querySelector(".mail-saved");
  if (!ul) {
    return;
  }
  const items = [];
  const starred = page.letters.filter((l) => page.stars.has(l.id)).sort((a, b) => b.at - a.at);
  for (const l of starred) {
    const g = l.group ? page.groups.get(l.group) : null;
    const contact = page.contacts.get(l.with) || newContact(l.with, "person", "", "");
    const from = g
      ? `${l.dir === "out" ? "You" : writerOf(l, contact)} in ${g.name}`
      : (l.dir === "out" ? `You to ${nameOf(contact)}` : nameOf(contact));
    const a = el("a", { href: letterHref(l) },
      el("span", { class: "conv-who" }, el("strong", {}, from)),
      el("span", { class: "conv-last" }, (l.text || "").slice(0, 120)),
      el("span", { class: "conv-when" }, when(l.at)));
    items.push(el("li", { class: "saved-item", "data-id": l.id }, ...itemCheckbox(`the letter of ${when(l.at)}`), a));
  }
  if (!items.length) {
    items.push(el("li", { class: "hint" }, "No starred letters. A star keeps a letter here: choose Star in the letter's ⋯ menu."));
  }
  fill(ul, items);
}

function drawFind() {
  const el = ui.el;
  const panel = document.querySelector(".mail-results");
  const tab = document.querySelector('.reader-tabs [data-tab="find"]');
  const section = document.getElementById("tab-find");
  if (!panel || !tab || !section) {
    return;
  }
  const words = findWords(page.find);
  if (!words.length) {
    tab.hidden = true;
    section.hidden = true;
    panel.replaceChildren();
    if (activeTab() === "find") {
      showTab("direct");
    }
    return;
  }
  let count = 0;
  const groups = [];
  for (const conv of [...page.conversations, ...(page.groupConvs || [])]) {
    const found = [];
    for (const l of [...conv.letters].reverse()) {
      const ranges = hits(String(l.text || ""), words);
      if (ranges) {
        found.push([l, ranges]);
      }
    }
    if (!found.length) {
      continue;
    }
    count += found.length;
    const ul = el("ul", { class: "annotation-links find-list" });
    for (const [l, ranges] of found.slice(0, FIND_PER_CONVERSATION)) {
      const cut = snippet(String(l.text || ""), ranges);
      ul.append(el("li", { class: "find-item", "data-id": l.id },
        el("a", { href: letterHref(l) },
          el("span", { class: "conv-when" }, `${l.dir === "out" ? "You · " : ""}${when(l.at)}`),
          el("span", { class: "find-snippet" }, cut.prefix, ...marked(cut.piece, cut.ranges), cut.suffix))));
    }
    groups.push(el("h3", { class: "list-title" }, nameOf(conv.contact)), ul);
  }
  if (!groups.length) {
    groups.push(el("p", { class: "hint" }, "No letter here has these words."));
  }
  panel.replaceChildren(...groups);
  tab.hidden = false;
  section.hidden = false;
  tab.querySelector(".tab-count").textContent = String(count);
  tab.setAttribute("aria-label", `Search results: ${count}`);
}

// ---- Tabs and the list toolbar ----

function activeTab() {
  const a = document.querySelector(".reader-tabs a.active");
  return a ? a.dataset.tab : "direct";
}

function showTab(name) {
  const sidebar = document.getElementById("sidebar");
  if (!sidebar) {
    return;
  }
  for (const a of sidebar.querySelectorAll(".reader-tabs a")) {
    const on = a.dataset.tab === name;
    a.classList.toggle("active", on);
    if (on) {
      a.setAttribute("aria-current", "true");
    } else {
      a.removeAttribute("aria-current");
    }
  }
  for (const panel of sidebar.querySelectorAll(".tab-panel")) {
    panel.classList.toggle("active", panel.dataset.tab === name);
  }
  if (name !== "find") {
    sessionSet(TAB_KEY, name);
  }
  syncTools();
}

/** What the toolbar acts on: the open tab's panel, or the people shown in its place. */
function listShown() {
  if (peopleShown()) {
    return document.querySelector(".mail-known");
  }
  return membersShown() ? document.querySelector(".mail-members") : document.querySelector(".tab-panel.active");
}

/** The Groups tab is open and shows a group's people. */
function membersShown() {
  return Boolean(page.members) && activeTab() === "groups";
}

/** The group Members would show: the one checked, else the open one; null if unclear. */
function membersOf() {
  const ids = checked();
  const id = ids.length === 1 ? ids[0] : ids.length ? null : wanted().with;
  return id && groupConvOf(id) ? id : null;
}

function checked() {
  const panel = listShown();
  return panel ? [...panel.querySelectorAll(".item-select:checked")].map((box) => box.closest("li").dataset.id) : [];
}

function named(node, text) {
  node.title = text;
  node.setAttribute("aria-label", text);
}

/**
 * The toolbar of the lists, as the reader's: the list actions while the open tab has
 * something to check (their buttons for the checked), and the pager on every tab.
 */
function syncTools() {
  const actions = document.querySelector(".sidebar-tools .list-actions");
  if (!actions) {
    return;
  }
  const tab = activeTab();
  const panel = listShown();
  const people = membersShown() ? groupConvOf(page.members) : null;
  const boxes = panel ? [...panel.querySelectorAll(".item-select")] : [];
  for (const box of boxes) {
    box.closest("li").classList.toggle("selected", box.checked);
  }
  // People is there even with no conversation to check.
  actions.hidden = boxes.length === 0 && !people && tab !== "direct";
  const ids = checked();
  const n = ids.length;
  const none = n === 0;
  const known = peopleShown();
  const direct = tab === "direct" && !known && boxes.length > 0;
  const read = actions.querySelector(".list-read");
  const del = actions.querySelector(".list-delete");
  const unstar = actions.querySelector(".list-unstar");
  const more = actions.querySelector(".list-more");
  read.hidden = tab === "saved" || Boolean(people) || (tab === "direct" && !direct);
  del.hidden = !direct;
  // The people of a group: Remove (one's own group), Rename and Leave behind ⋯.
  const own = Boolean(people) && startedHere(people.group);
  const inIt = Boolean(people) && people.group.state === "joined";
  const remove = actions.querySelector(".list-remove");
  const members = actions.querySelector(".list-members");
  remove.hidden = !own;
  members.hidden = tab !== "groups" && tab !== "direct";
  members.setAttribute("aria-pressed", String(Boolean(people) || known));
  const target = people || tab !== "groups" ? null : membersOf();
  members.disabled = tab === "groups" && !people && !target;
  named(members, tab === "direct" ? (known ? "Back to the conversations" : "People") : people ? "Back to the groups"
    : target ? `Members of ${groupConvOf(target).group.name}` : "Members (open or select one group)");
  actions.querySelector(".list-block").hidden = !direct;
  actions.querySelector(".list-rename").hidden = !own;
  actions.querySelector(".list-leave").hidden = !inIt;
  more.hidden = !direct && !inIt;
  if (actions.hidden || more.hidden || (direct && none)) {
    more.open = false;
  }
  unstar.hidden = tab !== "saved";
  for (const b of [del, unstar, remove]) {
    b.disabled = none;
  }
  // Mark read only where it changes something.
  const fresh = boxes.some((box) => box.checked && box.closest("li").classList.contains("unread"));
  read.disabled = !fresh;
  more.classList.toggle("disabled", direct && none);
  const what = (one, many) => none ? " (select items first)" : n === 1 ? ` the selected ${one}` : ` ${n} selected ${many}`;
  named(read, none ? "Mark read (select items first)" : !fresh ? "Mark read (nothing unread is selected)" : `Mark${what("conversation", "conversations")} read`);
  del.querySelector(".menu-label").textContent = n > 1 ? `Delete ${n}` : "Delete";
  named(unstar, `Unstar${what("letter", "letters")}`);
  named(remove, `Remove${what("person", "people")}`);
  // Write: a letter to the people checked; several make a group, oneself counted.
  const write = actions.querySelector(".list-write");
  const tooMany = n > 1 && n + 1 > groupMembers();
  write.hidden = !known || boxes.length === 0;
  write.disabled = none || tooMany;
  named(write, tooMany ? `Write (a group has at most ${groupMembers()} people, you included)` : `Write to${none ? " people (select them first)" : what("person", "people")}`);
  // Block: one or more people (never a library).
  const block = actions.querySelector(".list-block");
  block.disabled = none || ids.some((id) => (page.contacts.get(id) || {}).kind === "library");
  block.querySelector(".menu-label").textContent = n > 1 ? `Block ${n}` : "Block";
  const all = actions.querySelector(".select-all");
  all.closest(".select-all-box").hidden = boxes.length === 0;
  all.checked = boxes.length > 0 && n === boxes.length;
  all.indeterminate = n > 0 && n < boxes.length;
  named(all, all.checked ? "Clear the selection" : "Select all");
  syncPager();
}

// The ‹ › buttons page through the open tab (the sidebar scrolls), as in the reader
// (reader.js, which is not loaded here); each is disabled at its end.
let syncPager = () => {};

function setupPager() {
  const sidebar = document.getElementById("sidebar");
  const tools = sidebar && sidebar.querySelector(".sidebar-tools");
  const pager = tools && tools.querySelector(".tab-pager");
  if (!pager) {
    return;
  }
  const [up, down] = pager.querySelectorAll("[data-page]");
  tools.hidden = false;
  syncPager = () => {
    up.disabled = sidebar.scrollTop <= 0;
    down.disabled = sidebar.scrollTop + sidebar.clientHeight >= sidebar.scrollHeight - 1;
  };
  pager.addEventListener("click", (event) => {
    const button = event.target.closest("[data-page]");
    if (button) {
      // The visible part below the sticky head, less a little overlap.
      const head = pager.closest(".sidebar-head").getBoundingClientRect().height;
      const step = Math.max(sidebar.clientHeight - head - 40, 40);
      sidebar.scrollBy({ top: Number(button.dataset.page) * step, behavior: "smooth" });
    }
  });
  sidebar.addEventListener("scroll", () => syncPager(), { passive: true });
  // The window's size, the sidebar's width, a phone's sidebar opened.
  new ResizeObserver(() => syncPager()).observe(sidebar);
  syncPager();
}

function setupTools() {
  const sidebar = document.getElementById("sidebar");
  const actions = sidebar && sidebar.querySelector(".list-actions");
  if (!actions) {
    return;
  }
  // A click in an item's padding (not on its link) checks it, as in the reader: on a
  // touch screen the padding is the box's target (reader.css).
  sidebar.addEventListener("click", (event) => {
    const padded = event.target.matches(".annotation-links li") ? event.target.querySelector(":scope > .item-select") : null;
    if (padded) {
      padded.checked = !padded.checked;
      syncTools();
    }
  });
  sidebar.addEventListener("change", (event) => {
    if (event.target.matches(".item-select")) {
      syncTools();
    }
  });
  actions.querySelector(".select-all").addEventListener("change", (event) => {
    const panel = listShown();
    for (const box of panel ? panel.querySelectorAll(".item-select") : []) {
      box.checked = event.target.checked;
    }
    syncTools();
  });
  const run = (selector, fn) => actions.querySelector(selector).addEventListener("click", async () => {
    const ids = checked();
    if (!ids.length) {
      return;
    }
    const details = actions.querySelector(".list-more");
    details.open = false;
    // Done: nothing is checked any more. Not confirmed (false) or failed: as it was.
    try {
      if (await fn(ids) !== false) {
        for (const box of listShown().querySelectorAll(".item-select:checked")) {
          box.checked = false;
        }
      }
    } catch (e) {
      alert(e && e.message ? e.message : String(e));
    }
    draw();
  });
  // People on Direct; on Groups the people of the group shown (`page.members`).
  actions.querySelector(".list-members").addEventListener("click", () => {
    if (activeTab() === "direct") {
      showPeople(!page.people);
      return;
    }
    showMembers(membersShown() ? null : membersOf());
  });
  const ofGroup = (selector, fn) => actions.querySelector(selector).addEventListener("click", async () => {
    actions.querySelector(".list-more").open = false;
    const conv = page.members ? groupConvOf(page.members) : null;
    if (!conv) {
      return;
    }
    try {
      if (await fn(conv.group) === false) {
        return;
      }
      await load();
    } catch (e) {
      alert(e && e.message ? e.message : String(e));
    }
    draw();
  });
  ofGroup(".list-rename", async (g) => {
    const name = prompt("The group's name:", g.name);
    if (name === null || !name.trim()) {
      return false;
    }
    return renameGroup(page.p, g.key, name);
  });
  ofGroup(".list-leave", async (g) => {
    if (!confirm(`Leave ${g.name}? The others are told; you get its letters no more, and only an invitation brings you back.`)) {
      return false;
    }
    return leaveGroup(page.p, g.key);
  });
  run(".list-remove", async (ids) => {
    const g = page.groups.get(page.members);
    if (g.members.length - ids.length < 2) {
      throw new Error("A group has at least two people: leave it instead.");
    }
    const names = ids.map((id) => memberAddress(g, id)).join(", ");
    const away = ids.every((id) => ["left", "declined", "uninvited"].includes(memberState(g, id)));
    if (!confirm(away ? `Take ${names} off the group's list? They are not in the group already.`
      : `Remove ${names} from the group? They are told, and get its letters no more.`)) {
      return false;
    }
    await removeFromGroup(page.p, g.key, ids);
    await load();
    return true;
  });
  run(".list-write", async (ids) => {
    const rows = [...document.querySelectorAll(".mail-known-list li[data-id]")].filter((li) => ids.includes(li.dataset.id));
    if (rows.length === 1) {
      // One person: as a press on them, their letters or a new one.
      const link = rows[0].querySelector("a");
      return link.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
    }
    if (!beginLetter(rows.map((li) => li.dataset.address).join(", "))) {
      return false;
    }
    closeSidebarOnPhone();
    location.hash = "new";
    return true;
  });
  run(".list-read", async (ids) => {
    for (const id of ids) {
      await markRead(page.p, id, page.letters);
    }
    regroup();
    refreshTab();
  });
  run(".list-delete", async (ids) => {
    const text = ids.length === 1
      ? "Delete every letter of this conversation here? The other side keeps their copies."
      : `Delete every letter of these ${ids.length} conversations here? The other side keeps their copies.`;
    if (!confirm(text)) {
      return false;
    }
    for (const id of ids) {
      await deleteConversation(page.p, id);
    }
    await load();
    if (ids.includes(wanted().with)) {
      history.replaceState(null, "", location.pathname);
    }
    refreshTab();
  });
  run(".list-block", async (ids) => {
    const names = ids.map((id) => fullOf(page.contacts.get(id))).join(", ");
    if (!confirm(`Block ${names}? The hub refuses their letters to you; they are not told. Their letters here are deleted.`)) {
      return false;
    }
    for (const id of ids) {
      await setPerson(page.p, "block", party(page.contacts.get(id) || { account: id }));
      page.blocked.add(id);
      await deleteConversation(page.p, id);
    }
    await load();
    if (ids.includes(wanted().with)) {
      history.replaceState(null, "", location.pathname);
    }
    refreshTab();
  });
  run(".list-unstar", async (ids) => {
    for (const id of ids) {
      await setStar(page.p, id, false);
      page.stars.delete(id);
    }
  });
}

// ---- Stars ----

async function toggleStar(id) {
  const on = !page.stars.has(id);
  await setStar(page.p, id, on);
  if (on) {
    page.stars.add(id);
  } else {
    page.stars.delete(id);
  }
  for (const node of document.querySelectorAll(".mail-letter")) {
    if (node.dataset.id === id) {
      node.classList.toggle("starred", on);
      node.querySelector(".letter-star .menu-label").textContent = on ? "Unstar" : "Star";
    }
  }
  drawSaved();
  syncTools();
  updateStatus();
}

/** The letter at the top of the column, or the one with the keyboard focus (the status line). */
function topLetter() {
  const focused = document.activeElement && document.activeElement.closest && document.activeElement.closest(".mail-letter");
  if (focused) {
    return focused;
  }
  const bar = document.querySelector(".topbar");
  const head = document.querySelector(".running-head");
  let limit = 0;
  for (const b of [bar, head]) {
    if (b) {
      const r = b.getBoundingClientRect();
      if (r.height > 0 && getComputedStyle(b).visibility !== "hidden" && getComputedStyle(b).display !== "none") {
        limit = Math.max(limit, r.bottom);
      }
    }
  }
  const all = [...document.querySelectorAll(".mail-letter")];
  return all.find((node) => node.getBoundingClientRect().bottom > limit + 8) || all[all.length - 1] || null;
}

// ---- The running head and the status line ----

let statusFrame = 0;
function updateStatus() {
  cancelAnimationFrame(statusFrame);
  statusFrame = requestAnimationFrame(() => {
    const progress = document.querySelector(".status-line .status-progress");
    const title = document.querySelector(".running-title");
    const unsent = document.querySelector(".status-line .status-unsent");
    const want = wanted();
    const conv = want.with ? conversationOf(want.with) : null;
    if (title) {
      title.textContent = want.write ? "New letter" : conv ? whoText(conv.contact) : "Mail";
    }
    const node = conv ? topLetter() : null;
    if (progress) {
      if (node && conv) {
        const index = conv.letters.findIndex((l) => l.id === node.dataset.id);
        const l = conv.letters[index];
        const n = newestFirst() ? conv.letters.length - index : index + 1;
        progress.textContent = l ? `Letter ${n} of ${conv.letters.length} · ${when(l.at)}` : "";
      } else {
        progress.textContent = "";
      }
    }
    if (unsent) {
      unsent.hidden = !page.letters.some((l) => l.dir === "out" && l.state && l.state !== "sent");
    }
  });
}

// ---- Drawing ----

let drawing = Promise.resolve();

/** Draws the sidebar and the column from what is kept in memory. */
function draw() {
  drawing = drawing.then(drawNow).catch((e) => console.error(e));
  return drawing;
}

async function drawNow() {
  const want = wanted();
  const wide = !shelfgaugeReader.phone.matches;
  let open = want.with || null;
  // A wide screen opens the newest conversation; a phone shows the list first.
  if (!open && !want.write && wide && page.conversations.length) {
    open = page.conversations[0].contact.account;
    history.replaceState(null, "", `#with=${open}`);
  }
  drawDirect(open);
  drawGroups(open);
  drawSaved();
  drawFind();
  syncTools();
  let nodes;
  if (want.write || (!open && !page.conversations.length)) {
    nodes = newLetterNodes();
  } else if (open && groupConvOf(open)) {
    nodes = groupNodes(groupConvOf(open));
  } else if (open) {
    nodes = conversationNodes(conversationOf(open));
  } else {
    nodes = [ui.el("h1", { class: "mail-with" }, "Mail"), ...notices(),
      ui.el("p", { class: "hint" }, "Choose a conversation from the list, or write a new letter (the pen, or w).")];
  }
  // The same view drawn again keeps its place; another one is scrolled to.
  const key = `${open || ""}|${want.letter || ""}|${want.write ? "new" : ""}`;
  const same = key === page.shown;
  // Another group opened: the members of the one before give way to the list.
  if (!same && page.members && page.members !== open && groupConvOf(open)) {
    page.members = null;
    drawMembers();
    syncTools();
  }
  if (!same && open && groupConvOf(open) && activeTab() === "direct") {
    showTab("groups");
  }
  page.shown = key;
  const y = window.scrollY;
  // Oldest first, read to the end: a letter that comes meanwhile is shown.
  const letters = open ? conversationOf(open).letters : [];
  const newest = letters.length ? letters[letters.length - 1].id : null;
  const follow = same && !newestFirst() && newest !== page.newest
    && y + window.innerHeight >= root.scrollHeight - 8;
  page.newest = newest;
  // A field of the form being typed in gets the focus back, with its selection.
  const active = document.activeElement;
  const typing = same && active instanceof HTMLElement && active.closest("#hub-app .hub-mail-form")
    ? { name: active.getAttribute("name"), start: active.selectionStart, end: active.selectionEnd }
    : null;
  ui.show(...nodes);
  // The reply line before the scrolling: the room below the letters is made first.
  // A group has it only while one is in it.
  const inGroup = open ? groupConvOf(open) : null;
  dockReply(open && !want.write && (!inGroup || inGroup.group.state === "joined") ? open : null);
  if (same) {
    window.scrollTo({ top: y });
    if (follow) {
      [...document.querySelectorAll(".mail-letter")].pop()?.scrollIntoView({ block: "start" });
    }
    const field = typing && typing.name ? document.querySelector(`#hub-app .hub-mail-form [name="${typing.name}"]`) : null;
    if (field) {
      field.focus({ preventScroll: true });
      try {
        field.setSelectionRange(typing.start, typing.end);
      } catch (e) {
        // Not a text field.
      }
    }
  } else if (want.letter) {
    const target = [...document.querySelectorAll(".mail-letter")].find((n) => n.dataset.id === want.letter);
    if (target) {
      target.scrollIntoView({ block: "start" });
      target.focus({ preventScroll: true });
      // Flashes, as a place a link leads to in a book.
      target.classList.remove("mail-flash");
      void target.offsetWidth;
      target.classList.add("mail-flash");
    }
  } else if (open) {
    // The newest letter in view: the end of the conversation, oldest first.
    if (newestFirst()) {
      window.scrollTo({ top: 0 });
    } else {
      const all = document.querySelectorAll(".mail-letter");
      const last = all[all.length - 1];
      if (last) {
        last.scrollIntoView({ block: "start" });
      }
    }
  } else if (want.write) {
    window.scrollTo({ top: 0 });
    const field = document.getElementById("hub-mail-to");
    if (field && wide) {
      field.focus();
    }
  }
  updateStatus();
  updateFits();
  if (open) {
    const conv = conversationOf(open);
    if (conv.unread) {
      await markRead(page.p, open, page.letters);
      regroup();
      drawDirect(open);
      drawGroups(open);
      syncTools();
      refreshTab();
    }
  }
}

// ---- Focus mode, the keys, the Aa panel ----

const root = document.documentElement;
const focused = () => root.classList.contains("reading-focus");
const phone = () => shelfgaugeReader.phone.matches;
const panelOpen = () => {
  const panel = document.getElementById("reader-settings");
  return (Boolean(panel) && panel.matches(":popover-open"))
    || (document.activeElement instanceof Element && document.activeElement.matches(".find-input"));
};

function peek(on) {
  root.classList.toggle("topbar-peek", on);
  alignReply();
}

/** Focus mode on a column that fits the window: the top bar stays (reader.js's rule). */
function updateFits() {
  const bar = document.querySelector(".topbar");
  const barHeight = bar ? bar.getBoundingClientRect().height : 0;
  const fits = root.classList.contains("page-fits");
  const content = document.body.scrollHeight - (fits ? barHeight : 0);
  const view = window.visualViewport ? window.visualViewport.height : window.innerHeight;
  root.classList.toggle("page-fits", focused() && content + barHeight <= view + 1);
}

function setFocus(on) {
  if (!phone()) {
    shelfgaugeReader.setFocus(on);
  }
  updateFits();
  peek(panelOpen());
  syncSettings();
  updateStatus();
}

function setupFocus() {
  const focusButton = document.querySelector(".focus-button");
  if (focusButton) {
    focusButton.hidden = false;
    focusButton.addEventListener("click", () => setFocus(!focused()));
  }
  // On a wide screen the sidebar toggle leaves focus mode (as in the reader).
  document.addEventListener("click", (event) => {
    if (!focused() || phone() || !event.target.closest(".sidebar-toggle")) {
      return;
    }
    setFocus(false);
    const toggle = document.querySelector(".sidebar-toggle");
    if (toggle.getAttribute("aria-expanded") === "true") {
      event.stopPropagation();
    }
  }, { capture: true });
  // On a phone a conversation or letter chosen in the open sidebar closes it.
  document.addEventListener("click", (event) => {
    const link = event.target.closest(".sidebar a[href]");
    if (link && !link.closest(".reader-tabs")) {
      closeSidebarOnPhone();
    }
  });
  // On a touch screen a tap on the column shows or hides the top bar and the reply
  // line (as a tap in the reader's text); not on a link, a button, a menu or a field,
  // nor when it ends a selection.
  const coarse = window.matchMedia("(pointer: coarse)");
  document.querySelector(".mail-column")?.addEventListener("click", (event) => {
    if (!focused() || panelOpen() || !(phone() || coarse.matches)
      || document.body.classList.contains("sidebar-shown")) {
      return;
    }
    if (event.target.closest("a, button, summary, details, input, textarea, select, label, [contenteditable]")) {
      return;
    }
    const selection = window.getSelection();
    if (selection && !selection.isCollapsed) {
      return;
    }
    peek(!root.classList.contains("topbar-peek"));
  });
  // The top bar comes back on scroll up and at the top edge.
  let lastY = window.scrollY;
  window.addEventListener("scroll", () => {
    const y = window.scrollY;
    const delta = y - lastY;
    updateStatus();
    if (!focused() || panelOpen() || (Math.abs(delta) < 8 && y > 0)) {
      return;
    }
    lastY = y;
    peek(delta < 0 || y <= 0);
  }, { passive: true });
  let peekByMouse = false;
  document.addEventListener("mousemove", (event) => {
    if (!focused() || panelOpen()) {
      return;
    }
    if (event.clientY <= 6) {
      peek(true);
      peekByMouse = true;
    } else if (peekByMouse) {
      const top = document.querySelector(".topbar");
      if (top && event.clientY > top.getBoundingClientRect().bottom + 48) {
        peek(false);
        peekByMouse = false;
      }
    }
  });
  window.addEventListener("resize", () => {
    updateFits();
    updateStatus();
  });
  shelfgaugeReader.phone.addEventListener("change", () => {
    updateFits();
    syncSettings();
  });
}

const JUMP_MS = 2000;

/**
 * The round button over a long conversation: it leads to the end the column is scrolled
 * towards, shows only while that end is more than a screen away, and goes after a pause
 * (not from under the pointer or the keyboard focus).
 */
function setupJump() {
  const jump = document.querySelector(".mail-jump");
  if (!jump) {
    return;
  }
  let lastY = window.scrollY;
  let timer = 0;
  const hide = () => {
    clearTimeout(timer);
    jump.classList.remove("shown");
  };
  const rest = () => {
    clearTimeout(timer);
    timer = setTimeout(() => (jump.matches(":hover, :focus-visible") ? rest() : hide()), JUMP_MS);
  };
  window.addEventListener("scroll", () => {
    const y = window.scrollY;
    const up = y < lastY;
    const left = up ? y : root.scrollHeight - window.innerHeight - y;
    if (!wanted().with || left <= window.innerHeight) {
      lastY = y;
      hide();
      return;
    }
    if (Math.abs(y - lastY) < 8) {
      return;
    }
    lastY = y;
    jump.classList.toggle("up", up);
    named(jump, up === newestFirst() ? "To the newest letter" : "To the oldest letter");
    placeJump();
    jump.classList.add("shown");
    rest();
  }, { passive: true });
  jump.addEventListener("click", () => {
    // At once: a smooth way through a long conversation takes long and flickers.
    window.scrollTo({ top: jump.classList.contains("up") ? 0 : root.scrollHeight, behavior: "instant" });
    hide();
  });
}

function setupKeys() {
  document.addEventListener("keydown", (event) => {
    if (event.ctrlKey || event.metaKey || event.altKey) {
      return;
    }
    const target = event.target;
    const typing = target instanceof HTMLInputElement && !["radio", "checkbox"].includes(target.type)
      || target instanceof HTMLTextAreaElement
      || target instanceof HTMLSelectElement
      || (target instanceof HTMLElement && target.isContentEditable);
    if (typing) {
      return;
    }
    switch (event.key) {
      case "Escape":
        // The search first, then focus mode (app.js closes the phone's sidebar).
        if (panelOpen()) {
          break;
        }
        if (page.find) {
          clearFind();
        } else if (focused() && !phone()) {
          setFocus(false);
        }
        break;
      case "/":
      case "s": {
        // app.js would focus the field too; here the top bar is shown first.
        event.preventDefault();
        const input = document.querySelector(".mail-find .find-input");
        if (input) {
          peek(true);
          input.focus();
          input.select();
        }
        break;
      }
      case "f":
        event.preventDefault();
        setFocus(!focused());
        break;
      case "w":
        event.preventDefault();
        location.hash = "new";
        break;
      case "r":
        if (wanted().with) {
          event.preventDefault();
          openReply();
        }
        break;
      case "-":
        event.preventDefault();
        stepSetting("size", -1);
        break;
      case "=":
      case "+":
        event.preventDefault();
        stepSetting("size", 1);
        break;
      case "0":
        event.preventDefault();
        saveSetting("size", shelfgaugeReader.OPTIONS.size[0]);
        break;
      default:
    }
  });
}

function clearFind() {
  const input = document.querySelector(".mail-find .find-input");
  if (input) {
    input.value = "";
  }
  const had = Boolean(page.find);
  page.find = "";
  if (had) {
    draw();
  }
  return had;
}

function setupFind() {
  const form = document.querySelector(".mail-find");
  const input = form && form.querySelector(".find-input");
  if (!input) {
    return;
  }
  let timer = 0;
  const search = (raw) => {
    const was = page.find;
    page.find = raw.trim();
    drawFind();
    if (page.find && !was) {
      showTab("find");
    } else {
      syncTools();
    }
    // The open conversation's hits marked.
    if (wanted().with) {
      draw();
    }
  };
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    search(input.value);
    if (page.find) {
      showTab("find");
      // A phone shows the results: the sidebar opens over the column.
      if (phone()) {
        input.blur();
        document.body.classList.add("sidebar-shown");
        document.querySelector(".sidebar-toggle")?.setAttribute("aria-expanded", "true");
      }
    }
  });
  input.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(() => search(input.value), FIND_DEBOUNCE_MS);
  });
  // Esc in the field only leaves it (app.js blurs it); a second Esc clears the search.
  input.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      event.preventDefault();
    }
  });
  const close = form.querySelector(".find-close");
  if (close) {
    close.hidden = false;
    for (const type of ["pointerdown", "mousedown"]) {
      close.addEventListener(type, (e) => e.preventDefault());
    }
    close.addEventListener("click", () => {
      clearFind();
      input.blur();
    });
  }
}

// The Aa panel: the reader's settings (theme.js), without the ones for pages, and the
// order of letters.
let steps = null;

function saveSetting(name, value) {
  const current = shelfgaugeReader.current();
  current[name] = value;
  shelfgaugeReader.save(current);
  syncSettings();
  updateFits();
  updateStatus();
}

function stepSetting(name, delta) {
  const list = steps[name];
  const index = list.indexOf(shelfgaugeReader.current()[name]) + delta;
  if (index >= 0 && index < list.length) {
    saveSetting(name, list[index]);
  }
}

function applyTheme(theme) {
  const value = shelfgaugeReader.setTheme(theme);
  const select = document.querySelector(".theme-select");
  if (select) {
    select.value = value;
  }
  document.dispatchEvent(new CustomEvent("shelfgauge:theme", { detail: value }));
}

function syncSettings() {
  const focusButton = document.querySelector(".focus-button");
  if (focusButton) {
    focusButton.setAttribute("aria-pressed", String(focused()));
  }
  const form = document.querySelector("#reader-settings form");
  if (!form) {
    return;
  }
  const settings = shelfgaugeReader;
  const current = settings.current();
  current.theme = settings.choice();
  current.order = newestFirst() ? "new" : "old";
  for (const [name, value] of Object.entries(current)) {
    for (const input of form.querySelectorAll(`input[name="${name}"]`)) {
      if (input.type === "radio") {
        input.checked = input.value === value;
      }
    }
  }
  const font = form.querySelector('select[name="font"]');
  if (font) {
    font.value = current.font;
    font.className = `font-select font-${current.font}`;
  }
  form.elements.focus.checked = focused();
  form.elements.focus.disabled = phone();
  if (form.elements.status) {
    form.elements.status.checked = current.status === "on";
  }
  const text = document.querySelector(".mail-column .text");
  const article = document.querySelector(".mail-column");
  if (text && article) {
    const style = getComputedStyle(text);
    const fontSize = parseFloat(style.fontSize);
    const width = getComputedStyle(article).maxWidth;
    const shown = {
      size: `${Math.round(fontSize)}px`,
      leading: String(Math.round((parseFloat(style.lineHeight) / fontSize) * 100) / 100),
      width: width === "none" ? "Full" : `${Math.round(parseFloat(width))}px`,
    };
    for (const fieldset of form.querySelectorAll(".stepper")) {
      const name = fieldset.dataset.name;
      const list = steps[name];
      fieldset.querySelector('[data-step="-1"]').disabled = current[name] === list[0];
      fieldset.querySelector('[data-step="1"]').disabled = current[name] === list[list.length - 1];
      fieldset.querySelector(".step-value").textContent = shown[name];
    }
  }
  // The circles of Custom and Auto in their colors (CSSOM: the CSP allows no style
  // attributes), as reader.js draws them.
  const palette = typeof shelfgaugePalette === "undefined" ? null : shelfgaugePalette;
  const derived = palette && root.dataset.cbg ? palette.derive(root.dataset.cbg, root.dataset.caccent) : null;
  if (derived) {
    form.style.setProperty("--swatch-custom", `radial-gradient(circle, ${derived.accent} 0 32%, ${derived.bg} 35%)`);
  } else {
    form.style.removeProperty("--swatch-custom");
  }
  const pairSet = form.querySelector(".theme-pair");
  if (pairSet) {
    pairSet.hidden = settings.choice() !== "";
    const backgrounds = [];
    for (const name of Object.keys(settings.AUTO)) {
      const select = pairSet.querySelector(`select[name="${name}"]`);
      const value = settings.AUTO[name].includes(root.dataset[name]) ? root.dataset[name] : settings.AUTO[name][0];
      if (select && select.value !== value) {
        select.value = value;
      }
      const circle = form.querySelector(`.swatch-row .swatch-${value} span`);
      backgrounds.push(value === "custom" && derived
        ? derived.bg
        : circle ? getComputedStyle(circle).backgroundColor : name === "tdark" ? "#0d1117" : "#ffffff");
    }
    form.style.setProperty("--swatch-auto", `linear-gradient(135deg, ${backgrounds[0]} 50%, ${backgrounds[1]} 50%)`);
    const dark = window.matchMedia("(prefers-color-scheme: dark)").matches;
    const [systemSide, otherSide] = dark ? ["night", "day"] : ["day", "night"];
    const note = pairSet.querySelector(".pair-note");
    if (note) {
      note.textContent = settings.autoFlipped()
        ? `The ${otherSide}'s theme for now: tap Auto again for the ${systemSide}'s.`
        : `Tap Auto again for the ${otherSide}'s theme for now.`;
      note.hidden = false;
    }
  }
  const colorSet = form.querySelector(".theme-colors");
  if (colorSet) {
    const shown = settings.custom();
    colorSet.hidden = !shown;
    if (shown) {
      for (const [name, value] of [["cbg", root.dataset.cbg || shown.bg], ["caccent", root.dataset.caccent || shown.accent]]) {
        const input = colorSet.querySelector(`input[name="${name}"]`);
        if (input.value !== value) {
          input.value = value;
        }
      }
    }
  }
}

function setupSettings() {
  const settings = shelfgaugeReader;
  steps = {};
  for (const name of ["size", "leading", "width"]) {
    steps[name] = [...settings.OPTIONS[name]].sort((a, b) => Number(a) - Number(b));
  }
  const panel = document.getElementById("reader-settings");
  const form = panel && panel.querySelector("form");
  const button = document.querySelector(".settings-button");
  if (!panel || !form || !button) {
    return;
  }
  if (!("showPopover" in panel)) {
    panel.remove();
    return;
  }
  // Nothing turns pages here: their settings are left out.
  for (const name of [".awake", ".highlight", ".turn"]) {
    form.querySelector(`.setting${name}`)?.remove();
  }
  const el = ui.el;
  // The theme is shared with the books; the rest is Mail's own (theme.js).
  form.querySelector(".theme-colors")?.after(el("p", { class: "setting-note mail-settings-note" },
    "The theme is the whole app's; the settings below are for Mail only."));
  const order = el("fieldset", { class: "setting mail-order" }, el("legend", {}, "Letters"),
    el("label", {}, el("input", { type: "radio", name: "order", value: "old" }), el("span", {}, "Oldest first")),
    el("label", {}, el("input", { type: "radio", name: "order", value: "new" }), el("span", {}, "Newest first")),
    el("p", { class: "setting-note" }, "Who may write to you: ", el("a", { href: `${store.base}/device#mail` }, "My account → Mail settings"), "."));
  form.querySelector(".settings-foot").before(order);
  button.hidden = false;
  form.addEventListener("submit", (event) => event.preventDefault());
  form.addEventListener("change", (event) => {
    const input = event.target;
    if (input.name === "theme") {
      applyTheme(input.value);
    } else if (input.name === "order") {
      localSet(ORDER_KEY, input.value === "new" ? "new" : null);
      draw();
    } else if (input.name in settings.AUTO) {
      settings.setAuto({ [input.name]: input.value });
    } else if (input.type === "color") {
      settings.setColors({ [input.name]: input.value });
    } else if (input.name === "focus") {
      setFocus(input.checked);
    } else if (input.type === "checkbox") {
      saveSetting(input.name, input.checked ? "on" : "off");
    } else if (input.name in settings.OPTIONS) {
      saveSetting(input.name, input.value);
    }
    syncSettings();
  });
  form.addEventListener("input", (event) => {
    if (event.target.type === "color") {
      settings.setColors({ [event.target.name]: event.target.value });
    }
  });
  form.addEventListener("click", (event) => {
    const input = event.target;
    if (input instanceof HTMLInputElement && input.name === "theme" && input.value === "" && settings.choice() === "") {
      settings.flipAuto();
      syncSettings();
      return;
    }
    const stepButton = event.target.closest("[data-step]");
    if (stepButton) {
      stepSetting(stepButton.closest(".stepper").dataset.name, Number(stepButton.dataset.step));
    } else if (event.target.closest(".settings-reset")) {
      settings.save({});
      syncSettings();
      updateFits();
    }
  });
  panel.addEventListener("toggle", (event) => {
    if (event.newState === "open") {
      syncSettings();
    }
    peek(event.newState === "open");
  });
  document.addEventListener("shelfgauge:theme", syncSettings);
  syncSettings();
}

/** The ⋯ menus (of a letter, of the lists) close on a click elsewhere and on Esc. */
function setupMenus() {
  document.addEventListener("click", (event) => {
    for (const menu of document.querySelectorAll("details.list-more[open]")) {
      if (!menu.contains(event.target)) {
        menu.open = false;
      }
    }
  });
  document.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") {
      return;
    }
    for (const menu of document.querySelectorAll("details.list-more[open]")) {
      menu.open = false;
      menu.querySelector("summary").focus();
      event.stopImmediatePropagation();
      return;
    }
    // Then the people shown: back to the tab's list (a field is only left, app.js).
    if ((membersShown() || peopleShown()) && !panelOpen() && sidebarVisible()
      && !event.target.closest?.("input:not([type=checkbox]), textarea, select, [contenteditable]")) {
      if (peopleShown()) {
        showPeople(false);
      } else {
        showMembers(null);
      }
      event.stopImmediatePropagation();
    }
  }, true);
  // A menu opened: its first item takes the focus.
  document.addEventListener("toggle", (event) => {
    const menu = event.target;
    if (menu instanceof HTMLDetailsElement && menu.matches(".list-more") && menu.open) {
      menu.querySelector(".menu button:not(:disabled)")?.focus();
    }
  }, true);
}

function setupTopbar() {
  // The pen: New letter. Reply is the line docked under an open conversation.
  const write = document.querySelector(".mail-write");
  if (write) {
    write.hidden = false;
    write.addEventListener("click", () => {
      location.hash = "new";
    });
  }
  window.addEventListener("resize", () => alignReply());
  // A phone's keyboard opens and closes: the reply panel follows it.
  window.visualViewport?.addEventListener("resize", () => alignReply());
  window.visualViewport?.addEventListener("scroll", () => alignReply());
  const sidebar = document.getElementById("sidebar");
  if (sidebar) {
    sidebar.classList.add("tabbed");
    for (const a of sidebar.querySelectorAll(".reader-tabs a")) {
      a.addEventListener("click", (event) => {
        event.preventDefault();
        // A tab shows its list: pressed again it leaves the people.
        page.members = null;
        page.people = false;
        drawMembers();
        drawPeople();
        showTab(a.dataset.tab);
      });
    }
    const saved = sessionGet(TAB_KEY);
    showTab(["saved", "groups"].includes(saved) ? saved : "direct");
  }
}

/** Whether a letter was begun on this page and not sent (the avatar's link asks). */
export function hasDraft() {
  return [...page.drafts.values()].some((d) => (d.text || "").trim() || (d.to || "").trim());
}

/**
 * The page `/mail`: the letters kept here at once, then the hub's new letters.
 * `helpers` are the app's (`el`, `show`, `dropAccount`, `syncAccount`).
 */
export async function mailPage(helpers) {
  ui = helpers;
  const el = ui.el;
  let p = await store.current();
  if (!p) {
    document.querySelector(".layout")?.classList.add("mail-signed-out");
    ui.show(el("h1", { class: "mail-with" }, "Mail"), el("p", {}, "Sign in first: letters are kept in your account."),
      el("p", {}, el("a", { class: "button primary", href: `${store.base}/signin` }, "Sign in")));
    return;
  }
  page.p = p;
  const accountLine = document.querySelector(".mail-account");
  if (accountLine) {
    accountLine.textContent = `${p.name}.${p.handle}@${account.hubName()}`;
    accountLine.hidden = false;
  }
  setupTopbar();
  setupMenus();
  setupTools();
  setupPager();
  setupFocus();
  setupJump();
  setupKeys();
  setupFind();
  setupSettings();
  await load();
  // A phone starts with the list of conversations (the sidebar over the column).
  const want = wanted();
  if (phone() && !want.with && !want.write && page.conversations.length) {
    document.body.classList.add("sidebar-shown");
    document.querySelector(".sidebar-toggle")?.setAttribute("aria-expanded", "true");
  }
  window.addEventListener("hashchange", () => {
    // Another conversation (or New letter): drawNow docks its own reply line; the
    // draft of this one is kept.
    draw();
  });
  await draw();
  // Then the hub: new letters, the key put, the settings for the warning.
  try {
    p = await ui.syncAccount(p);
    page.p = p;
    const kept = (await settings(p).catch(() => null)) || {};
    page.mailFrom = kept.mail_from || null;
    page.blocked = new Set(await Promise.all((kept.blocked || []).map((e) => elsewhere.key(e.hub, e.account))));
    page.groupMembers = Number(kept.group_members) || null;
    page.maxLetterBytes = Number(kept.max_letter_bytes) || null;
    await load();
    // Drafts and the place in the column are kept.
    await draw();
    refreshTab();
  } catch (e) {
    if (e instanceof store.Unpaired) {
      await ui.dropAccount(p);
    }
  }
}

/**
 * Shows the unread letters kept here: their number in the page's Mail tab, or in a book
 * the envelope in the status line (`.status-mail`, its number in the hint only).
 */
export async function refreshTab() {
  const tab = document.querySelector("a[data-mail-tab]");
  const mark = document.querySelector(".status-mail");
  if (!tab && !mark) {
    return;
  }
  const n = await unread(await store.current().catch(() => null)).catch(() => 0);
  if (mark) {
    mark.href = `${store.base}/mail`;
    mark.title = n === 1 ? "1 unread letter" : `${n} unread letters`;
    mark.hidden = n === 0;
  }
  if (!tab) {
    return;
  }
  tab.textContent = n ? `Mail (${n})` : "Mail";
  if (n) {
    tab.setAttribute("aria-label", `Mail, ${n} unread`);
  } else {
    tab.removeAttribute("aria-label");
  }
}

/**
 * My account's Mail settings for account `p` (`ui.el`): who may write, the people
 * allowed, the people blocked. `ui.state(text)` is told who may write, for the line of
 * the folded section it is in.
 */
export async function settingsSection(p, helpers) {
  ui = helpers;
  const el = ui.el;
  const section = el("section", { class: "hub-mail-settings" });
  const status = el("p", { class: "muted", role: "status" });
  let s;
  try {
    s = await settings(p);
  } catch (e) {
    section.append(el("p", { class: "muted" }, "Offline: the settings are on the hub."));
    return section;
  }
  const host = account.hubName();
  const tell = (value) => helpers.state?.(value === "library" ? "from your library" : "also from people you allow");
  tell(s.mail_from);
  const choice = (value, text) => {
    const input = el("input", { type: "radio", name: `mail-from-${p.account}`, value });
    input.checked = s.mail_from === value;
    input.addEventListener("change", async () => {
      try {
        await setMailFrom(p, value);
        tell(value);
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
      ul.append(el("li", {}, `<${e.address}@${e.hub || host}> `, button(text, async () => {
        await setPerson(p, action, { id: e.account, hub: e.hub });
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
      await setPerson(p, "allow", party({ account: found.id, hub: found.hub, hub_account: found.hub_account }));
      section.replaceWith(await settingsSection(p, helpers));
    } catch (e) {
      if (e instanceof AddressTaken) {
        status.replaceChildren(...holderQuestion(p, e, () => form.requestSubmit(), status));
      } else {
        status.textContent = e && e.message ? e.message : String(e);
      }
    } finally {
      allowButton.disabled = false;
    }
  });
  section.append(form);
  return section;
}
