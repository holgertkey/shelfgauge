// Find a library (V3 Phase 48): the page `/to#<address>` and the field on it. The
// address after `#` never reaches the hub (the browser keeps the fragment); the app
// reads it, asks the hub (`POST /api/lookup`, a signed-in device only, S34) and shows
// the library's card with its address next to the name (S18).
//
// The library's public keys are pinned in a personal record `pin` (under the person's
// personal key, synced to their devices; the home library reads none of it). The WASM
// binding `judgeLookup` (shelfgauge_core::card::judge) compares the hub's answer with
// the pin: the same keys, a change signed by the pinned ones (a quiet line), or a
// warning with Continue and Cancel (S14). A library of another hub is looked up through
// this one (V3 Phase 59); its pin is kept by its network id (elsewhere.js). Text from the hub goes in as text only.
import * as access from "./access.js";
import * as account from "./account.js";
import * as elsewhere from "./elsewhere.js";
import * as store from "./store.js";

const base = store.base;
let ui = null;

/** The name of `hub` (null: this one) as addresses name it. */
async function hubName(hub) {
  const wasm = await account.wasm();
  return hub || wasm.normalizeHub(account.hubName()) || account.hubName();
}

/** The body of a look-up of the library `parsed` (elsewhere.read) with the pin `kept`. */
function lookupBody(parsed, kept) {
  const body = { address: parsed.hub ? parsed.full : parsed.handle };
  if (kept) {
    body.since = kept.value.generation;
  }
  return body;
}

/** The address in the page's fragment (`/to#smiths`), decoded; "" for none. */
function fragmentAddress() {
  try {
    return decodeURIComponent(location.hash.slice(1)).trim();
  } catch (e) {
    return "";
  }
}

/**
 * Reads `text` as a library's address: `{ kind, handle, full, hub }`, or `{ error }` in
 * words.
 */
async function readAddress(text) {
  try {
    const parsed = await elsewhere.read(text);
    if (parsed.kind === "person") {
      return { error: `${parsed.full} is a person's address: write to them in Mail (New letter), or look up their library: ${elsewhere.address(parsed.hub, parsed.handle)}.` };
    }
    if (parsed.kind === "pattern") {
      return { error: "Give one library's address, such as smiths." };
    }
    return parsed;
  } catch (e) {
    return { error: e && e.message ? e.message : "This is not an address." };
  }
}

/** The pin of `full` kept by account `p` (the newest, should there be two): `{ id, value }`, or null. */
async function pinOf(p, full) {
  const pins = await store.records(p, "pin").catch(() => []);
  return pins
    .filter((r) => r.value && r.value.address === full)
    .sort((a, b) => Number(b.value.updated_at || 0) - Number(a.value.updated_at || 0))[0] || null;
}

/** Whether two JSON values are equal, whatever the order of their keys. */
function sameJson(a, b) {
  const sorted = (v) => (v && typeof v === "object" && !Array.isArray(v)
    ? Object.keys(v).sort().map((k) => [k, sorted(v[k])])
    : Array.isArray(v) ? v.map(sorted) : v);
  return JSON.stringify(sorted(a)) === JSON.stringify(sorted(b));
}

/**
 * Keeps `pin` (the WASM's) of a library of `hub` for account `p` as the one pin of its
 * address (a pin of another library under the same address is deleted); false on a device without the
 * personal key. An unchanged pin is not written again.
 */
async function keepPin(p, pin, kept, hub) {
  const id = await elsewhere.key(hub, pin.library);
  if (kept && kept.id === id && sameJson(kept.value, pin)) {
    return true;
  }
  try {
    await store.write(p, "pin", id, pin);
    for (const other of await store.records(p, "pin")) {
      if (other.id !== id && other.value && other.value.address === pin.address) {
        await store.remove(p, "pin", other.id);
      }
    }
    store.push(p).catch(() => {});
    return true;
  } catch (e) {
    if (e instanceof store.NoPersonalKey) {
      return false;
    }
    throw e;
  }
}

/** Thrown by `currentKeys` when the library's keys are not taken; `message` is for the person. */
export class KeysNotTaken extends Error {}

/** Thrown when the keys could not be asked for now: it says nothing about them. */
export class KeysNotNow extends KeysNotTaken {}

/**
 * The current keys (`{ seal, generation }`) of the library at address `full` (as kept
 * in an `access` record), looked up again for account `p` and judged against its pin:
 * kept the same, or changed with the pinned keys' signature (the pin moves on). A
 * change without it, or another library under the address, throws KeysNotTaken: the
 * person decides on the Find a library page.
 */
export async function currentKeys(p, full) {
  const wasm = await account.wasm();
  const parsed = await elsewhere.read(full);
  const kept = await pinOf(p, full);
  const response = await store.api("lookup", store.json("POST", lookupBody(parsed, kept)), p.token);
  if (response.status === 404 || response.status === 410) {
    throw new KeysNotTaken(`No library has the address ${full} any more.`);
  }
  if (!response.ok) {
    const answer = await response.json().catch(() => ({}));
    const message = elsewhere.refusal(answer.error, parsed.hub) || answer.message || `The hub refused the look-up (${response.status}).`;
    throw new KeysNotNow(message);
  }
  const found = await response.text();
  const judged = JSON.parse(wasm.judgeLookup(found, full, await hubName(parsed.hub), kept ? JSON.stringify(kept.value) : "", Math.floor(Date.now() / 1000)));
  if (judged.verdict === "new" || judged.verdict === "same" || judged.verdict === "signed_change") {
    await keepPin(p, judged.pin, kept, parsed.hub);
    const keys = JSON.parse(found).keys;
    if (keys) {
      return keys;
    }
  }
  throw new KeysNotTaken(judged.verdict === "no_keys"
    ? `${full} runs an older shelfgauge: it cannot be asked.`
    : `The keys of ${full} changed: look it up again (Find a library) and decide whether to trust it.`);
}

/** A date in words, in English as the rest of the app ("3 Dec 2026"). */
const DAY = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short", year: "numeric" });

function day(seconds) {
  return DAY.format(new Date(seconds * 1000));
}

/** The card as the page shows it: the name with the address beside it (S18). */
function cardNode(full, card) {
  const el = ui.el;
  const name = card && card.name ? card.name : null;
  const head = el("h2", { class: "hub-card-name" });
  if (name) {
    head.append(name, " ", el("span", { class: "muted hub-card-address" }, `<${full}>`));
  } else {
    head.append(full);
  }
  const nodes = [head];
  if (card && card.description) {
    nodes.push(el("p", { class: "hub-card-description" }, card.description));
  }
  const facts = [];
  if (card && card.languages && card.languages.length) {
    facts.push(`Languages: ${card.languages.join(", ")}`);
  }
  facts.push(card && card.mode === "on_request" ? "Takes requests for its catalog." : "Answers only its own members.");
  nodes.push(el("p", { class: "muted" }, facts.join(" · ")));
  if (!card) {
    nodes.push(el("p", { class: "hint" }, "This library shows no card: only its address is known."));
  }
  return el("section", { class: "hub-card" }, ...nodes);
}

/** The look-up form, filled with `value`. */
function form(value, onSubmit) {
  const el = ui.el;
  const input = el("input", {
    type: "text", id: "hub-find-library", name: "address", value, autocomplete: "off",
    spellcheck: "false", autocapitalize: "none", placeholder: "smiths", "aria-describedby": "hub-find-hint",
  });
  const f = el("form", { class: "hub-find-library" },
    el("label", { for: "hub-find-library" }, "A library's address"),
    input,
    el("button", { type: "submit", class: "primary" }, "Find"),
    el("p", { class: "hint", id: "hub-find-hint" }, "The hub sees which library you look up, not why. A library of another hub, such as smiths@hub.example.org, is asked for there: that hub sees that someone of this hub looks it up."));
  f.addEventListener("submit", (event) => {
    event.preventDefault();
    onSubmit(input.value);
  });
  return f;
}

/** The result area's nodes for an answer of the hub to account `p`. */
async function answerNodes(p, parsed, response, redraw) {
  const el = ui.el;
  if (response.status === 404) {
    return [el("p", { role: "status" }, `No library has the address ${parsed.full}. Check its spelling, or ask for a link to it.`)];
  }
  if (response.status === 410) {
    return [el("p", { role: "status" }, `The library ${parsed.full} is no longer here: it was deleted from the hub.`)];
  }
  if (response.status === 429) {
    return [el("p", { role: "status" }, "Too many look-ups for now: try again later.")];
  }
  if (!response.ok) {
    const body = await response.json().catch(() => ({}));
    return [el("p", { role: "alert" }, elsewhere.refusal(body.error, parsed.hub) || body.message || `The hub refused the look-up (${response.status}).`)];
  }
  const found = await response.text();
  const kept = await pinOf(p, parsed.full);
  const wasm = await account.wasm();
  const now = Math.floor(Date.now() / 1000);
  const judged = JSON.parse(wasm.judgeLookup(found, parsed.full, await hubName(parsed.hub), kept ? JSON.stringify(kept.value) : "", now));
  const card = cardNode(parsed.full, judged.card);
  // The catalog's part (V3 Phase 50): asked with the keys just accepted.
  const catalogPart = async () => {
    const keys = JSON.parse(found).keys;
    const library = {
      library: await elsewhere.key(parsed.hub, judged.pin.library), address: parsed.full,
      hub: parsed.hub, hub_library: judged.pin.library,
      name: judged.card && judged.card.name ? judged.card.name : "",
      mode: judged.card ? judged.card.mode : "closed",
    };
    try {
      return await access.panel(p, ui, library, keys, () => redraw(parsed.full));
    } catch (e) {
      return el("p", { role: "alert" }, e && e.message ? e.message : "The catalog's part could not be shown.");
    }
  };
  switch (judged.verdict) {
    case "no_keys":
      return [card, el("p", { class: "hint" }, `${parsed.full} exists, but its library runs an older shelfgauge: it cannot be asked yet.`)];
    case "new":
    case "same":
    case "signed_change": {
      const pinned = await keepPin(p, judged.pin, kept, parsed.hub);
      const nodes = [card];
      if (judged.verdict === "signed_change") {
        nodes.push(el("p", { class: "muted", role: "status" }, `${parsed.full} changed its keys on ${day(judged.at)}, signed by its previous keys.`));
      }
      if (!pinned) {
        nodes.push(el("p", { class: "hint" }, "This device does not hold your personal key, so it cannot remember this library's keys."));
      }
      nodes.push(await catalogPart());
      return nodes;
    }
    default: {
      // "changed" or "other_library": the person decides.
      const text = judged.verdict === "other_library"
        ? `${parsed.full} is now another library than the one you looked up before.`
        : `The keys of ${parsed.full} changed. It may be a new computer of the library, or someone posing as it.`;
      const go = el("button", { type: "button" }, "Continue");
      const stop = el("button", { type: "button" }, "Cancel");
      const warning = el("div", { class: "notice error", role: "alert" },
        el("span", {}, text, " Continue only if you trust it, e.g. the library told you so."), go, stop);
      go.addEventListener("click", async () => {
        await keepPin(p, judged.pin, kept, parsed.hub);
        warning.replaceWith(card, await catalogPart());
      });
      stop.addEventListener("click", () => redraw(""));
      return [warning];
    }
  }
}

/**
 * The page `/to#<address>`: the field, and the card of the address in the fragment.
 * `helpers` are the app's (`el`, `show`, `dropAccount`, `pageTabs`); signed in, the page
 * tabs show Explore, where Find a library leads from.
 */
export async function findPage(helpers) {
  ui = helpers;
  const el = ui.el;
  const p = await store.current();
  const wanted = fragmentAddress();
  if (!p) {
    ui.show(el("h1", {}, "Find a library"),
      el("p", {}, wanted ? `Sign in to look up ${wanted}: only people with an account on this hub look libraries up.` : "Sign in first: only people with an account on this hub look libraries up."),
      el("p", {}, el("a", { class: "button primary", href: `${base}/signin?then=${encodeURIComponent(`/to${location.hash}`)}` }, "Sign in")));
    return;
  }
  const result = el("div", { class: "hub-find-result", "aria-live": "polite" });
  const redraw = async (text) => {
    const value = text.trim();
    if (location.hash.slice(1) !== value) {
      history.replaceState(null, "", value ? `#${encodeURIComponent(value)}` : location.pathname);
    }
    show(value);
    if (!value) {
      result.replaceChildren();
      return;
    }
    const parsed = await readAddress(value);
    if (parsed.error) {
      result.replaceChildren(el("p", { role: "alert" }, parsed.error));
      return;
    }
    result.replaceChildren(el("p", { class: "muted", role: "status" }, "Looking it up…"));
    const kept = await pinOf(p, parsed.full);
    try {
      const response = await store.api("lookup", store.json("POST", lookupBody(parsed, kept)), p.token);
      result.replaceChildren(...await answerNodes(p, parsed, response, redraw));
    } catch (e) {
      if (e instanceof store.Unpaired) {
        await ui.dropAccount(p);
        return;
      }
      result.replaceChildren(el("p", { role: "alert" }, navigator.onLine ? (e.message || "The hub cannot be reached.") : "Offline: a library is looked up on the hub."));
    }
  };
  const show = (value) => ui.show(...ui.pageTabs("showcase", { title: null }), el("h1", {}, "Find a library"), form(value, redraw), result);
  window.addEventListener("hashchange", () => redraw(fragmentAddress()));
  await redraw(wanted);
}
