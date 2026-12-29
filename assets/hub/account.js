// A person's accounts (Phase 30): signing in with an address `name.library` and a
// password, redeeming an invite (a new account, or a new password through a reset
// link), and what My account changes with the current password.
//
// The password never leaves this page: the WASM module derives the login key (whose
// SHA-256 the hub keeps) and the wrapping key (which seals the account's key slots:
// the bundle, the account key and the personal key's generations) with Argon2id,
// never weaker than the built-in minimum. The derived keys stay in memory for one
// sign-in and are never stored. The personal key (V3 Phase 42) is made by the device
// that redeems a new person's invite and sealed only under a password set on a device
// that holds it, never under a reset link's (S3).
import * as c from "./crypto.js";
import * as elsewhere from "./elsewhere.js";
import * as store from "./store.js";

let wasmModule = null;

/** The WASM module (Argon2id and the address rules). */
export async function wasm() {
  if (!wasmModule) {
    wasmModule = import("./pkg/shelfgauge.js").then(async (m) => {
      await m.default();
      return m;
    });
  }
  return wasmModule;
}

/** The built-in rules: `{ memory_kib, iterations, salt_len, min_chars }`. */
export async function rules() {
  return JSON.parse((await wasm()).passwordRules());
}

/** The hub's own name, as addresses carry it (`location.host`). */
export function hubName() {
  return location.host;
}

/**
 * The address to sign in with on this hub, `name.library` (from `name.library` or
 * `name.library@<this hub>`), or null if the text is not one.
 */
export async function normalizeAddress(text) {
  return (await wasm()).normalizeSignIn(text, hubName()) || null;
}


/** A typed name in its stored form (one leading `@` allowed), or null if it breaks the rules. */
export async function normalizeName(text) {
  return (await wasm()).readLabel(text) || null;
}

/** The login key and the wrapping key (an AES key) of `password`. */
async function derive(password, salt, kdf) {
  const keys = (await wasm()).deriveKeys(password, salt, kdf.memory_kib, kdf.iterations);
  const login = keys.slice(0, 32);
  const wrapping = await c.aesKey(keys.subarray(32));
  keys.fill(0);
  return { login, wrapping };
}

/** The parameters for a new password: the hub's, never below the built-in minimum. */
async function newKdf() {
  const min = await rules();
  let hub = {};
  try {
    const response = await store.api("info");
    hub = (await response.json()).passwords || {};
  } catch (e) {
    // The minimum then.
  }
  return {
    memory_kib: Math.max(min.memory_kib, hub.memory_kib || 0),
    iterations: Math.max(min.iterations, hub.iterations || 0),
  };
}

/**
 * A new password as the hub stores it: `{ body, login }` with the request body
 * (login key, salt, parameters, the key slots sealed under the wrapping key) and the
 * login key for a retry. `slots` is the slot list (`[{ kind, key_id, key }]`).
 */
async function newPassword(password, slots) {
  const kdf = await newKdf();
  const salt = crypto.getRandomValues(new Uint8Array((await rules()).salt_len));
  const { login, wrapping } = await derive(password, salt, kdf);
  const bundle = await c.sealSlots(wrapping, "bundle", c.encodeSlots(slots));
  return {
    login,
    body: {
      login_key: c.base64url(login),
      salt: c.base64url(salt),
      kdf,
      bundle: c.base64url(bundle),
      generations: personalGenerations(slots),
    },
  };
}

/** The personal key generations of a slot list (what the hub keeps in clear). */
function personalGenerations(slots) {
  return slots.filter((s) => s.kind === c.PERSONAL_SLOT).map((s) => s.key_id).sort((a, b) => a - b);
}

/** A refusal of the hub as a message for the person. */
export class Refused extends Error {
  constructor(message, code, devices) {
    super(message);
    this.code = code;
    this.devices = devices || null;
  }
}

async function refusal(response) {
  const answer = await response.json().catch(() => ({}));
  const text = {
    invalid_login: "The address or the password is wrong.",
    invalid_secret: "This link was used already or has expired. Ask your library’s admin for a new one.",
    name_taken: "This name is taken in the library, or was until not long ago: choose another one.",
    device_limit: "Your account has as many devices as the hub allows: remove one to sign in here.",
    bundle_changed: "Your keys changed on another device meanwhile. Try again.",
    suspended: "The hub’s operator suspended this account: it can only read for now.",
    rate_limited: "Too many attempts. Wait a little and try again.",
    deleting: "Your library deletes your account soon: it can only read until then. Export your data in My account.",
    bad_request: answer.message || "The hub refused the request.",
  }[answer.error] || `The hub refused (${response.status}).`;
  const wait = response.headers.get("Retry-After");
  return new Refused(wait && answer.error === "rate_limited" ? `${text} (${wait} s)` : text, answer.error, answer.devices);
}

/**
 * Signs in to `address` with `password`; at the device limit throws a Refused with
 * `devices` and a `retry(removeDevice)` that signs in again without deriving the keys
 * a second time. Returns the account, shown from now on.
 */
export async function signIn(address, password) {
  const normalized = await normalizeAddress(address);
  if (!normalized) {
    throw new Refused("An address looks like grandma.smiths: your name, a dot, your library.", "bad_request");
  }
  const pre = await store.api("prelogin", store.json("POST", { address: normalized }));
  if (!pre.ok) {
    throw await refusal(pre);
  }
  const { salt, kdf } = await pre.json();
  const min = await rules();
  if (kdf.memory_kib < min.memory_kib || kdf.iterations < min.iterations) {
    throw new Refused("The hub asks for weaker password settings than this reader allows.", "bad_request");
  }
  const { login, wrapping } = await derive(password, c.unbase64url(salt), kdf);
  const attempt = async (removeDevice) => {
    const body = { address: normalized, login_key: c.base64url(login) };
    if (removeDevice !== undefined) {
      body.remove_device = removeDevice;
    }
    const response = await store.api("login", store.json("POST", body));
    if (!response.ok) {
      const e = await refusal(response);
      if (e.code === "device_limit") {
        e.retry = attempt;
      }
      throw e;
    }
    const issued = await response.json();
    const bundle = await store.api("bundle", {}, issued.token);
    if (!bundle.ok) {
      throw new Refused(`The hub did not give the account key (${bundle.status}).`, "bad_request");
    }
    const sealed = c.unbase64url((await bundle.json()).bundle);
    let slots;
    try {
      slots = await c.openSlots(wrapping, "bundle", sealed);
    } catch (e) {
      throw new Refused("This account’s keys were made by an older shelfgauge. Ask your library’s admin for a new invite.", "bad_request");
    }
    // Without the personal key in the bundle (after a reset), this device reads the
    // books but makes no marks until a device that holds it seals it again.
    let p = await store.register(issued, slots);
    p = await store.updateAccount(p, { devices_seen: null });
    return p;
  };
  return attempt(undefined);
}

/**
 * What an invite link `<secret>.<one-time key>` is for, without spending it:
 * `{ kind: "new" | "reset", handle, name, payload, secret, oneTime }`, the payload
 * opened (library, the name the admin gave, the keys).
 */
export async function previewInvite(fragment) {
  const dot = fragment.indexOf(".");
  const secret = fragment.slice(0, dot);
  let oneTime;
  try {
    oneTime = await c.aesKey(c.unbase64url(fragment.slice(dot + 1)));
  } catch (e) {
    oneTime = null;
  }
  if (dot < 1 || !oneTime || !/^[A-Za-z0-9_-]+$/.test(secret)) {
    throw new Refused("This invite link is incomplete. Open the whole link again.", "bad_request");
  }
  const response = await store.api("invites/preview", store.json("POST", { secret }));
  if (!response.ok) {
    throw await refusal(response);
  }
  const preview = await response.json();
  let payload;
  try {
    payload = await c.openInvite(oneTime, c.unbase64url(preview.payload));
  } catch (e) {
    throw new Refused("This invite link is damaged. Ask your library’s admin for a new one.", "bad_request");
  }
  return Object.assign({}, preview, { payload, secret });
}

/**
 * Spends an invite: a new account `name` with `password` (a reset keeps the
 * address), then this browser as its device, the library key of the invite, and for
 * a new account the person's display name as the `profile` record.
 */
export async function redeemInvite(preview, { name, password, displayName, removeDevice }) {
  const accountRaw = c.unbase64url(preview.payload.account_key);
  const slots = [{ kind: c.ACCOUNT_SLOT, key_id: 0, key: accountRaw }];
  if (preview.kind === "new") {
    // A new person's first device makes the personal key (generation 1).
    slots.push({ kind: c.PERSONAL_SLOT, key_id: 1, key: crypto.getRandomValues(new Uint8Array(32)) });
  }
  // A reset link's password only signs in (the admin may know it): the bundle gets the
  // account key alone, never the personal key (S3) — unless the person trusted their
  // recovery code to the library, which hands it over with the link: then the keys come
  // from the hub's copy (the admin could read them anyway, and the reader said so).
  if (preview.kind === "reset" && preview.payload.recovery_code) {
    const keys = await recoveryKeys(preview.payload.recovery_code);
    const address = `${preview.name}.${preview.handle}`;
    const opened = keys && await store.api("recover/open", store.json("POST", { address, login_key: c.base64url(keys.login) }));
    if (opened && opened.ok) {
      try {
        const copy = await c.openSlots(keys.wrapping, "recovery", c.unbase64url((await opened.json()).recovery));
        for (const s of copy) {
          if (s.kind === c.PERSONAL_SLOT) {
            slots.push(s);
          } else {
            s.key.fill(0);
          }
        }
      } catch (e) {
        // The copy is of another code: the account key alone, as without one.
      }
    }
  }
  const fresh = await newPassword(password, slots);
  const body = { secret: preview.secret, password: fresh.body };
  if (preview.kind === "new") {
    body.name = name;
  }
  if (removeDevice !== undefined) {
    body.remove_device = removeDevice;
  }
  const response = await store.api("invites/redeem", store.json("POST", body));
  if (!response.ok) {
    throw await refusal(response);
  }
  const issued = await response.json();
  const keys = { [preview.payload.library_key.key_id]: c.unbase64url(preview.payload.library_key.key) };
  let p = await store.register(issued, slots, keys);
  p = await store.updateAccount(p, { library_name: preview.payload.library_name });
  if (preview.kind === "new") {
    // No colour: the library keeps the one it gave the profile.
    await store.write(p, "profile", "profile", {
      display_name: displayName,
      updated_at: Math.floor(Date.now() / 1000),
    });
    try {
      await store.push(p);
    } catch (e) {
      // Pushed with the next sync.
    }
  }
  return p;
}

/**
 * How account `p`'s person appears in their library: the `profile` record with
 * `displayName` and `color` (0–7), pushed at once if the hub is reachable.
 */
export async function setAppearance(p, displayName, color) {
  await store.write(p, "profile", "profile", {
    color,
    display_name: displayName,
    updated_at: Math.floor(Date.now() / 1000),
  });
  try {
    await store.push(p);
  } catch (e) {
    // Pushed with the next sync.
  }
}

/** The login key of account `p`'s current password (checked by the hub on use). */
async function currentLogin(p, password) {
  const response = await store.api("bundle", {}, p.token);
  if (!response.ok) {
    throw new Refused("This account has no password yet: set one in your library.", "bad_request");
  }
  const { salt, kdf } = await response.json();
  const { login } = await derive(password, c.unbase64url(salt), kdf);
  return c.base64url(login);
}

async function confirmed(p, path, method, password, extra = {}) {
  const loginKey = await currentLogin(p, password);
  const response = await store.api(path, store.json(method, Object.assign({ login_key: loginKey }, extra)), p.token);
  if (!response.ok) {
    throw await refusal(response);
  }
  return response;
}

/**
 * Changes the password of account `p` (asks the current one): the bundle's slots
 * sealed under the new one, with the personal key generations this device holds (a
 * password set on a device that holds the key, S3). Based on the bundle as read: if
 * another device wrote it meanwhile, it is read again once.
 */
export async function changePassword(p, current, fresh, { extra = null } = {}) {
  for (let attempt = 0; ; attempt++) {
    const response = await store.api("bundle", {}, p.token);
    if (!response.ok) {
      throw new Refused("This account has no password yet.", "bad_request");
    }
    const { salt, kdf, bundle, rev } = await response.json();
    const old = await derive(current, c.unbase64url(salt), kdf);
    let slots;
    try {
      slots = await c.openSlots(old.wrapping, "bundle", c.unbase64url(bundle));
    } catch (e) {
      throw new Refused("The current password is wrong.", "invalid_login");
    }
    for (const held of await store.ringSlots(p)) {
      if (held.kind === c.PERSONAL_SLOT && !slots.some((s) => s.kind === held.kind && s.key_id === held.key_id)) {
        slots.push(held);
      } else {
        held.key.fill(0);
      }
    }
    // A generation made here for this change (Start anew), kept only once the hub
    // took the bundle that holds it.
    if (extra && !slots.some((s) => s.kind === extra.kind && s.key_id === extra.key_id)) {
      slots.push({ kind: extra.kind, key_id: extra.key_id, key: extra.key.slice() });
    }
    const next = await newPassword(fresh, slots);
    // Copies for this device: the slots themselves are zeroed now.
    const keep = slots.map((s) => ({ kind: s.kind, key_id: s.key_id, key: s.key.slice() }));
    slots.forEach((s) => s.key.fill(0));
    const changed = await store.api("password", store.json("POST", {
      login_key: c.base64url(old.login), new: next.body, rev,
    }), p.token);
    if (!changed.ok) {
      keep.forEach((s) => s.key.fill(0));
      const e = await refusal(changed);
      if (e.code === "bundle_changed" && attempt === 0) {
        continue;
      }
      throw e;
    }
    // This device now holds every generation the bundle had (S4: older notes of
    // another device become readable here and move to the newest).
    p = await store.adoptSlots(p, keep);
    // Not a change made elsewhere: no notice here.
    return store.updateAccount(p, { password_seen: Math.floor(Date.now() / 1000) });
  }
}

/**
 * Seals this device's generations into the bundle of account `p` again under the
 * same password and takes the bundle's into this device (**Keep older notes** and
 * **Get my notes here**, S4): a device holding a generation the bundle lacks, or
 * lacking one the bundle holds (a new password set on another device after a reset,
 * a generation started elsewhere).
 */
export function keepOlder(p, password) {
  return changePassword(p, password, password);
}

/**
 * **Set a new password on this device** after a reset (S3): the bundle sealed under
 * `fresh` with the keys this device holds, without the current password (the reset
 * link's, which the admin may know). Only a device signed in before the reset may.
 */
export async function setPasswordAfterReset(p, fresh) {
  for (let attempt = 0; ; attempt++) {
    const response = await store.api("bundle", {}, p.token);
    if (!response.ok) {
      throw new Refused("This account has no password yet.", "bad_request");
    }
    const { rev } = await response.json();
    const slots = await store.ringSlots(p);
    const next = await newPassword(fresh, slots);
    slots.forEach((s) => s.key.fill(0));
    const changed = await store.api("password/after-reset", store.json("POST", { new: next.body, rev }), p.token);
    if (!changed.ok) {
      const e = await refusal(changed);
      if (e.code === "bundle_changed" && attempt === 0) {
        continue;
      }
      if (e.code === "forbidden") {
        throw new Refused("Only a device signed in before the reset can do this; here, change your password with the one from the link.", "forbidden");
      }
      throw e;
    }
    return store.updateAccount(p, { password_seen: Math.floor(Date.now() / 1000) });
  }
}

/**
 * Starts the personal key anew on account `p` (S4: no other device and no code hold
 * it): a new generation, numbered after every one seen, sealed into the bundle under
 * a new password set here (`fresh`; `current` is the password now). The older notes
 * stay on the hub until a device that holds them comes back or **Forget old data**.
 */
export async function startAnew(p, current, fresh) {
  // After a reset only the records tell the generations there were: without them the
  // new key could take the number of an older one.
  await store.pull(p);
  const { newest } = await store.olderData(p);
  const info = await store.api("bundle", {}, p.token).then((r) => (r.ok ? r.json() : {}));
  const seen = Math.max(newest, ...(info.generations || [0]), ...store.generations(p));
  const key = crypto.getRandomValues(new Uint8Array(32));
  try {
    return await changePassword(p, current, fresh, { extra: { kind: c.PERSONAL_SLOT, key_id: seen + 1, key } });
  } finally {
    key.fill(0);
  }
}

// ---- The recovery code (V3 Phase 43) ----

/** The recovery login and wrapping key of a typed code, or null if it is not one. */
async function recoveryKeys(code) {
  const module = await wasm();
  const grouped = module.parseRecoveryCode(code);
  if (!grouped) {
    return null;
  }
  const keys = module.recoveryKeys(grouped);
  const login = keys.slice(0, 32);
  const wrapping = await c.aesKey(keys.subarray(32));
  keys.fill(0);
  return { grouped, login, wrapping };
}

/** A typed recovery code in its shown form, or null if it is not one. */
export async function parseRecoveryCode(text) {
  return (await wasm()).parseRecoveryCode(text) || null;
}

/** What the hub says of account `p`'s bundle and recovery copy (`GET /api/bundle`). */
export async function keyState(p) {
  const response = await store.api("bundle", {}, p.token);
  if (!response.ok) {
    return null;
  }
  return response.json();
}

/**
 * **New recovery code** for account `p`: a fresh code, the keys this device holds
 * sealed under it as the hub's copy (the old code opens nothing any more); asks the
 * current password (`null` for an account without one). With `trust` the code is also
 * given to the library (its admin can then read the personal data); without it any
 * copy the library kept is taken back. Returns the code, shown once.
 */
export async function newRecoveryCode(p, password, { trust = false } = {}) {
  const state = await keyState(p);
  const loginKey = password === null ? null : await currentLogin(p, password);
  const random = crypto.getRandomValues(new Uint8Array(17));
  const code = (await wasm()).recoveryCode(random);
  random.fill(0);
  const keys = await recoveryKeys(code);
  const slots = await store.ringSlots(p);
  const sealed = await c.sealSlots(keys.wrapping, "recovery", c.encodeSlots(slots));
  const body = {
    password: loginKey,
    recovery: { login_key: c.base64url(keys.login), sealed: c.base64url(sealed), generations: personalGenerations(slots) },
    rev: state ? state.recovery_rev : 0,
  };
  slots.forEach((s) => s.key.fill(0));
  keys.login.fill(0);
  const response = await store.api("recovery", store.json("PUT", body), p.token);
  if (!response.ok) {
    throw await refusal(response);
  }
  if (trust) {
    await store.write(p, "recovery_code", "code", { code, updated_at: Math.floor(Date.now() / 1000) });
  } else if (await store.get(p, "recovery_code", "code")) {
    await store.remove(p, "recovery_code", "code");
  }
  try {
    await store.push(p);
  } catch (e) {
    // Pushed with the next sync.
  }
  return code;
}

/** The text file of a recovery code (**Download**). */
export function recoveryFile(address, code) {
  const day = new Date().toISOString().slice(0, 10);
  return [
    "shelfgauge recovery code",
    "",
    `Address: ${address}`,
    `Code:    ${code}`,
    `Made:    ${day}`,
    "",
    "With this code you set a new password on the hub's page Forgot your password,",
    "and keep your notes, even with every device lost. Keep it where only you find it.",
    "",
  ].join("\n");
}

/**
 * The recovery page (S3): signs in to `address` with its recovery `code`, sets the
 * new password `fresh` here and adds this browser as a device; the other devices stay
 * signed in and are told. At the device limit throws a Refused with `devices` and a
 * `retry(removeDevice)`. Returns the account, shown from now on.
 */
export async function recover(address, code, fresh) {
  const normalized = await normalizeAddress(address);
  if (!normalized) {
    throw new Refused("An address looks like grandma.smiths: your name, a dot, your library.", "bad_request");
  }
  const keys = await recoveryKeys(code);
  if (!keys) {
    throw new Refused("A recovery code has 26 letters and digits, as it was shown to you.", "bad_request");
  }
  const opened = await store.api("recover/open", store.json("POST", { address: normalized, login_key: c.base64url(keys.login) }));
  if (!opened.ok) {
    const e = await refusal(opened);
    if (e.code === "invalid_login") {
      e.message = "The address or the recovery code is wrong.";
    }
    throw e;
  }
  let slots;
  try {
    slots = await c.openSlots(keys.wrapping, "recovery", c.unbase64url((await opened.json()).recovery));
  } catch (e) {
    throw new Refused("The hub's copy of your keys does not open with this code.", "bad_request");
  }
  const next = await newPassword(fresh, slots);
  const attempt = async (removeDevice) => {
    const body = { address: normalized, login_key: c.base64url(keys.login), password: next.body };
    if (removeDevice !== undefined) {
      body.remove_device = removeDevice;
    }
    const response = await store.api("recover", store.json("POST", body));
    if (!response.ok) {
      const e = await refusal(response);
      if (e.code === "device_limit") {
        e.retry = attempt;
      }
      throw e;
    }
    const issued = await response.json();
    let p = await store.register(issued, slots.map((s) => ({ kind: s.kind, key_id: s.key_id, key: s.key.slice() })));
    p = await store.updateAccount(p, { devices_seen: null, password_seen: Math.floor(Date.now() / 1000) });
    return p;
  };
  return attempt(undefined);
}

// ---- Export personal data (V3 Phase 43) ----

/** **Export personal data** of account `p`: the JSON file's text. */
export async function exportData(p) {
  const records = (await store.personalRecords(p)).map((r) => ({ kind: r.kind, record: r.value }));
  return (await wasm()).writeExport(fullAddress(p), Math.floor(Date.now() / 1000), JSON.stringify(records));
}

function fullAddress(p) {
  return `${p.name}.${p.handle}@${hubName()}`;
}

/**
 * **Import** an export file's `text` into account `p` (any account: moving between
 * libraries is an export and an import, S16). Returns `{ changed, skipped, from }`.
 */
export async function importData(p, text) {
  let parsed;
  try {
    parsed = JSON.parse((await wasm()).readExport(text));
  } catch (e) {
    throw new Refused(String(e.message || e), "bad_request");
  }
  for (const r of parsed.records) {
    if (r.kind === "pin") {
      // A pin names the library's own id: of another hub it is kept by its network id.
      const { hub } = await elsewhere.read(r.record.address).catch(() => ({ hub: null }));
      r.id = await elsewhere.key(hub, r.id);
    }
  }
  const changed = await store.importRecords(p, parsed.records);
  try {
    await store.push(p);
  } catch (e) {
    // Pushed with the next sync.
  }
  return { changed, skipped: parsed.skipped, from: parsed.address };
}

/**
 * Add a device (V3 Phase 42): a pairing for account `p` whose payload is this
 * device's key slots sealed under a fresh one-time key, which only the link carries.
 * Asks the current password when the account has one (a phone left unlocked does not
 * give the account away). Returns `{ link, expires_at }`.
 */
export async function addDevice(p, password) {
  const body = {};
  if (password !== null) {
    body.login_key = await currentLogin(p, password);
  }
  const raw = crypto.getRandomValues(new Uint8Array(32));
  const oneTime = await c.aesKey(raw);
  const slots = await store.ringSlots(p);
  body.payload = c.base64url(await c.sealSlots(oneTime, "pairing", c.encodeSlots(slots)));
  slots.forEach((s) => s.key.fill(0));
  const response = await store.api("pairings", store.json("POST", body), p.token);
  if (!response.ok) {
    raw.fill(0);
    throw await refusal(response);
  }
  const answer = await response.json();
  const link = `${location.origin}${store.base}/pair#${answer.secret}.${c.base64url(raw)}`;
  raw.fill(0);
  return { link, expires_at: answer.expires_at };
}

/** The devices of account `p`, their names opened: `[{ id, name, created_at, last_seen_at, current }]`. */
export async function devices(p) {
  const response = await store.api("devices", {}, p.token);
  if (!response.ok) {
    throw new Error(`The hub did not list the devices (${response.status}).`);
  }
  const list = (await response.json()).devices;
  for (const d of list) {
    try {
      d.name = d.name ? await c.openDeviceName(p.aes, c.unbase64url(d.name)) : null;
    } catch (e) {
      d.name = null;
    }
  }
  return list;
}

/** Removes another device of account `p` (asks the password). */
export function removeDevice(p, password, id) {
  return confirmed(p, `devices/${id}`, "DELETE", password);
}

/**
 * Removes other devices `ids` of account `p` with one password (its keys derived
 * once); answers how many went. Stops at the first refusal (a wrong password).
 */
export async function removeDevices(p, password, ids) {
  // `null`: the account has no password (paired only), and the hub asks none.
  const loginKey = password === null ? null : await currentLogin(p, password);
  let removed = 0;
  for (const id of ids) {
    const request = loginKey === null ? { method: "DELETE" } : store.json("DELETE", { login_key: loginKey });
    const response = await store.api(`devices/${id}`, request, p.token);
    if (!response.ok && response.status !== 404) {
      throw await refusal(response);
    }
    removed += 1;
  }
  return removed;
}

/** The most characters of a device's name. */
export const DEVICE_NAME_MAX = 40;

/**
 * Names this device of account `p` (sealed under the account key: the hub never sees
 * it); an empty name gives back the browser's own ("Chrome on Android"). A device
 * names only itself.
 */
export async function renameDevice(p, name) {
  const text = [...name.trim()].slice(0, DEVICE_NAME_MAX).join("") || store.deviceName();
  const sealed = c.base64url(await c.sealDeviceName(p.aes, text));
  const response = await store.api(`devices/${p.device}/name`, store.json("PUT", { name: sealed }), p.token);
  if (!response.ok) {
    throw await refusal(response);
  }
  return text;
}

/** Leaves the library: deletes account `p` on the hub (asks the password), then here. */
export async function leave(p, password) {
  try {
    await store.push(p);
  } catch (e) {
    // The marks not pushed go with the account anyway.
  }
  await confirmed(p, "account", "DELETE", password);
  await store.forget(p);
}

/**
 * The devices of account `p` added since this device last looked, by id (the first
 * look only remembers them). Updates what was seen.
 */
export async function newDevices(p) {
  const list = await devices(p);
  const seen = p.devices_seen;
  const ids = list.map((d) => d.id);
  if (!seen) {
    await store.updateAccount(p, { devices_seen: ids });
    return [];
  }
  return list.filter((d) => !d.current && !seen.includes(d.id));
}

/** Dismisses the notice of new devices: they count as seen. */
export async function seeDevices(p) {
  const list = await devices(p);
  return store.updateAccount(p, { devices_seen: list.map((d) => d.id) });
}

/** A password change the hub told for account `p` that this device has not shown yet. */
export async function passwordNotice(p) {
  const changed = await store.passwordChanged(p);
  if (!changed || (p.password_seen && changed.at <= p.password_seen)) {
    return null;
  }
  if (changed.via === "device" && changed.device === p.device) {
    return null;
  }
  return changed;
}

/** Dismisses the notice of a password change. */
export async function seePasswordChange(p) {
  const changed = await store.passwordChanged(p);
  return store.updateAccount(p, { password_seen: changed ? changed.at : Math.floor(Date.now() / 1000) });
}
