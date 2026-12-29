// People and libraries of other hubs in the reader (V3 Phase 59).
//
// A hub makes up the ids of its people and libraries, so another hub could claim the id
// of someone known here. What the reader keeps by an id (`access`, `pin`, `contact` and
// `letter` records) is therefore keyed by the party's network id (`key`, the core's
// shelfgauge_core::network) when the party is of another hub; the hub's name and the id
// there stand beside it (`hub`, and `hub_library` or `hub_account`) for the calls, which
// name both. A record between hubs is sealed to the network ids of both sides (`me`).
// A `hub` of null is this hub's own, where ids are used as they are.
import * as account from "./account.js";
import * as store from "./store.js";

// This hub's name for other hubs, "" when it exchanges with none; null: not asked yet.
let own = null;

/** This hub's name for other hubs (`network.name` of `GET /api/info`), or "" without one. */
async function ownName() {
  if (own === null) {
    const response = await store.api("info");
    if (!response.ok) {
      throw new store.Unreachable(`The hub is not available (${response.status}).`);
    }
    const { network } = await response.json();
    own = (network && network.name) || "";
  }
  return own;
}

/** The id the party `id` of `hub` is kept and compared by. */
export async function key(hub, id) {
  return hub ? (await account.wasm()).networkId(hub, id) : id;
}

/**
 * How account `p` is named in what is sealed between it and a party of `hub`:
 * `{ id, between }` (`between`: the record goes between hubs).
 */
export async function me(p, hub) {
  if (!hub) {
    return { id: p.account, between: false };
  }
  const name = await ownName();
  if (!name) {
    throw new Error("This hub does not exchange with other hubs.");
  }
  return { id: await key(name, p.account), between: true };
}

/**
 * Reads `text` as an address: the core's `{ kind, name?, handle, full }` with `hub` null
 * for this hub, under either of its names. Throws the reason in words.
 */
export async function read(text) {
  const wasm = await account.wasm();
  const parse = (address) => JSON.parse(wasm.parseAddress(address, account.hubName()));
  const parsed = parse(text);
  const local = parsed.full.slice(0, parsed.full.lastIndexOf("@"));
  const here = parse(local);
  if (parsed.hub === here.hub || parsed.hub === await ownName().catch(() => "")) {
    return Object.assign(here, { hub: null });
  }
  return parsed;
}

/** The address `address` (`name.handle` or `handle`) that `hub` gave, as it is kept. */
export function address(hub, address) {
  return hub ? `${address}@${hub}` : address;
}

/** What the refusal `code` of a call about a party of `hub` says, or null: not about hubs. */
export function refusal(code, hub) {
  switch (code) {
    case "peer_unreachable":
      return `The hub ${hub} does not answer now: try again later.`;
    case "peer_refused":
      return `The hub ${hub} does not take this now: try again later.`;
    case "hub_denied":
      return `This hub and ${hub} do not exchange with each other.`;
    case "hub_key_changed":
      return `The key of the hub ${hub} changed: nothing goes there until this hub's operator has looked at it.`;
    case "no_exchange":
      return `The hub ${hub} does not take this from other hubs.`;
    case "other_hub":
      return "This hub does not exchange with other hubs.";
    case "unsupported":
      return `The hub ${hub} runs another version of shelfgauge: this does not reach it yet.`;
    default:
      return null;
  }
}

/** Whether the refusal `code` means that nothing goes between this hub and the other one. */
export function isLasting(code) {
  return ["hub_denied", "hub_key_changed", "no_exchange", "other_hub"].includes(code);
}

/**
 * Whether the refusal `code` of something sent to another hub before says nothing about
 * that first try: this hub's own limits, and whatever ends the exchange.
 */
export function saysNothing(code) {
  return isLasting(code) || ["peer_unreachable", "peer_refused", "rate_limited", "mail_paused", "probation"].includes(code);
}

// How long a hub that did not answer is left alone by what the app asks by itself: each
// try takes seconds and one of the person's day's calls to other hubs.
const AWAY_MS = 3600000;

/** Whether `hub` did not answer a short while ago. */
export function isAway(hub) {
  return Date.now() - Number(sessionStorage.getItem(`shelfgauge-away-${hub}`) || 0) < AWAY_MS;
}

/** Notes that `hub` did not answer now. */
export function noteAway(hub) {
  sessionStorage.setItem(`shelfgauge-away-${hub}`, String(Date.now()));
}
