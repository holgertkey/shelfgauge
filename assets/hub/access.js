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
// Text from the hub and from libraries goes in as text only.
import * as account from "./account.js";
import * as c from "./crypto.js";
import { forgetOther, windowText } from "./showcase.js";
import * as store from "./store.js";

// The most audience key generations kept per library (the core's MAX_AUDIENCE_KEYS).
const MAX_AUDIENCE_KEYS = 4;

const KIND = "access";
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
  value.updated_at = nowS();
  await store.write(p, KIND, value.library, value);
  store.push(p).catch(() => {});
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
  return value.state;
}

/** What the hub's refusal of a request says to the person. */
function refusal(status, code, name) {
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
      return "Your library is new on this hub: its people can ask other libraries once its trial period is over.";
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
 * Sends (or sends again) the request kept in `value` to the library whose keys
 * (`{ seal, generation }`, from the lookup the person accepted) are `keys`, with the
 * name and message the person gave. Keeps the record's expiry; throws NotSent with
 * the hub's refusal (a refused first request is forgotten again).
 */
async function send(p, value, keys, who, message) {
  const wasm = await account.wasm();
  const seed = c.unbase64url(value.one_time_seed);
  let sealed;
  try {
    sealed = wasm.sealAccessRequest(c.unbase64url(keys.seal), keys.generation, value.library, p.account,
      value.request_id, wasm.publicKey("seal", seed), value.reply_token, who, message, random(32));
  } catch (e) {
    const what = e && e.message;
    throw new NotSent(what === "name" ? "Give a name of at most 64 characters." : what === "message" ? "The message is too long." : "The request could not be sealed.");
  }
  const body = {
    library: value.library, kind: "access_request", id: value.request_id,
    data: c.base64url(sealed), reply: c.base64url(wasm.tokenHash(value.reply_token)),
  };
  const response = await store.api("mailbox", store.json("POST", body), p.token);
  if (!response.ok) {
    const answer = await response.json().catch(() => ({}));
    throw new NotSent(refusal(response.status, answer.error, value.name || value.address));
  }
  const answer = await response.json();
  value.state = "sent";
  value.expires_at = Number(answer.expires_at) || null;
  delete value.who;
  delete value.message;
  await keep(p, value);
}

/**
 * Asks `library` (`{ library, address, name }`, its keys `keys`) for its catalog as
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
  await keep(p, value);
  try {
    await send(p, value, keys, who, message);
  } catch (e) {
    if (e instanceof NotSent) {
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
 * with it; this device forgets it.
 */
export async function cancel(p, value) {
  const response = await store.api("mailbox/withdraw", store.json("POST", { library: value.library, id: value.request_id }), p.token);
  if (!response.ok && response.status !== 404) {
    throw new Error(`The hub did not cancel the request (${response.status}).`);
  }
  await forget(p, value.library);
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
  let taken = 0;
  for (const record of inbox) {
    const form = wasm.accessForm(record.data);
    let used = false;
    for (const value of values) {
      if (form === "answer" && (value.state === "sending" || value.state === "sent") && value.one_time_seed) {
        let answer;
        try {
          answer = JSON.parse(wasm.openAccessAnswer(c.unbase64url(value.one_time_seed), value.library, p.account, value.request_id, record.data));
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
          message = JSON.parse(wasm.openAccessMessage(c.unbase64url(value.grant.grant_key), value.library, p.account, record.data));
        } catch (e) {
          continue;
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
  }
  return taken;
}

/** Explore with the catalog of the library of `value`, as account `p`. */
export function otherCatalogUrl(p, value) {
  return `${store.base}/showcase?${new URLSearchParams({ lib: p.account, from: value.library })}`;
}

/** The libraries account `p` has access to (their `access` records). */
export async function granted(p) {
  return (await all(p)).filter((v) => stateOf(v) === "granted" && v.grant);
}

/** The words for a request's state, for `value` (`name` is how the library is called). */
export function stateText(value, name) {
  switch (stateOf(value)) {
    case "sending":
      return "Not sent yet: this device was offline.";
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

/**
 * The part of a library's page (`/to#…`) about its catalog, for account `p`:
 * `library` `{ library, address, name, mode }` (the card as accepted), `keys` the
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
      actions.append(button(ui, "Send it now", async () => {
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
      actions.append(el("a", { class: "button primary", href: otherCatalogUrl(p, value) }, "Open its catalog"), " ");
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
    el("p", {}, `${name} takes requests for its catalog; its admin allows or declines each one.`),
    el("label", { for: "hub-access-name" }, "Your name, as the library sees it"), who,
    el("label", { for: "hub-access-message" }, "Who you are (optional)"), message,
    el("p", { class: "hint", id: "hub-access-hint" },
      `${name} sees your address ${p.name}.${p.handle}@${account.hubName()} and what you write here. The hub sees that you asked ${name} and when, not what you wrote. Once you have access, the hub also sees when your device fetches parts of its catalog, not what is in them. Without an answer the request expires after a while.`),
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
    const handle = String(value.address || "").split("@")[0];
    const name = value.name || value.address;
    const item = el("li", {},
      el("a", { href: `${store.base}/to#${encodeURIComponent(handle)}` }, name), " ",
      el("span", { class: "muted" }, `<${value.address}>`), el("br"),
      el("span", {}, stateText(value, name)));
    if (stateOf(value) === "granted") {
      item.append(" ", el("a", { href: otherCatalogUrl(p, value) }, "Open its catalog"));
    }
    list.append(item);
  }
  return el("section", { class: "hub-access-section" }, el("h3", {}, "Other libraries"), list);
}
