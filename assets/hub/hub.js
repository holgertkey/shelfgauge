// The hub's reader app: signing in (`/signin`, an address `name.library` and a
// password), redeeming an invite (`/invite#<secret>.<one-time key>`), pairing the
// owner's phone (`/pair#<secret>.<account key>`, or a book link with
// `#pair=<secret>.<key>`), the shelf of the active account (`/`, with "Open file" for
// book files; the avatar's menu switches accounts, V3 Phase 53.3), the library's
// Showcase (`/showcase`, showcase.js), Find a library (`/to#<address>`, lookup.js),
// My account (`/device`) and the reading view (`/r/<publication id>?part=<n>`) of a hub
// publication or of a book file's copy kept on this device (bookfile.js).
//
// Books arrive as encrypted blobs; crypto.js opens them, the WASM module
// (pkg/shelfgauge.js, the instance's own renderer) turns them into escaped HTML, and
// the page is then the instance's reading page: reader.js runs on it unchanged, with
// `window.shelfgaugeSource` giving it the pages of other parts. Text from records or
// the manifest goes into the page as text only (`textContent`), never as markup.
import * as account from "./account.js";
import * as bookfile from "./bookfile.js";
import * as c from "./crypto.js";
import { bookId, cardUrl, inCatalog, isOpenRequest, libraryOnlineAt, libraryWindow, onlineNode, refusalText, requestBook, showcasePage } from "./showcase.js";
import * as access from "./access.js";
import * as mail from "./mail.js";
import { findPage } from "./lookup.js";
import * as store from "./store.js";

const SHARE_SCALE = 10000;
const base = store.base;
const route = location.pathname.slice(base.length) || "/";

/** An element with text. */
function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(attrs)) {
    if (name === "class") {
      node.className = value;
    } else {
      node.setAttribute(name, value);
    }
  }
  node.append(...children);
  return node;
}

/** Whether `e` is only the hub being out of reach (offline, or the hub is down). */
function unreachable(e) {
  return !navigator.onLine || e instanceof TypeError || e instanceof store.Unreachable;
}

/** Where the reader learns how to sign this browser in. */
function signedOutHelp() {
  return [
    el("h1", {}, "This device is not signed in"),
    el("p", {}, "Books on this hub open only on the devices of their library's members."),
    el("p", {}, el("a", { class: "button primary", href: `${base}/signin` }, "Sign in"),
      ` with the address your library's admin gave you (like grandma.smiths@${account.hubName()}) and your password.`),
    el("p", { class: "muted" }, "Invited? Open the invite link you got. The library's owner pairs their phone with the QR code on the library's computer."),
    el("p", { class: "muted" }, "Signed in before? The browser may have cleared this site's data (Safari does after a week without a visit, unless the app is on the home screen). Sign in again; your marks are kept in your library."),
  ];
}

// A message shown once on the next page (another account is active, one was dropped).
const FLASH = "shelfgauge-flash";

function setFlash(text, { error = false } = {}) {
  try {
    sessionStorage.setItem(FLASH, JSON.stringify({ text, error }));
  } catch (e) {
    // Not shown then.
  }
}

// How long a message left for a page stays over it.
const FLASH_MS = 8000;

/**
 * Shows the message left for this page: for a while at the bottom, an error above the
 * app until it is dismissed.
 */
function showFlash() {
  let flash = null;
  try {
    flash = JSON.parse(sessionStorage.getItem(FLASH));
    sessionStorage.removeItem(FLASH);
  } catch (e) {
    // Nothing to show.
  }
  if (!flash) {
    return;
  }
  const app = document.getElementById("hub-app");
  if (flash.error && app) {
    app.before(notice(flash.text, { error: true, dismiss: () => {} }));
    return;
  }
  const box = floatingNotice(flash.text);
  if (!flash.error) {
    setTimeout(() => box.remove(), FLASH_MS);
  }
}

/** A message at the bottom over the page, with `action` (a button) and a dismiss. */
function floatingNotice(text, { action = null, cls = "" } = {}) {
  const close = el("button", { type: "button", class: "hub-continue-close", title: "Dismiss", "aria-label": "Dismiss" }, "✕");
  const box = el("div", { class: `hub-continue ${cls}`.trim(), role: "status", lang: "en" }, el("span", {}, text), ...(action ? [action] : []), close);
  close.addEventListener("click", () => box.remove());
  document.body.append(box);
  return box;
}

/** The library's name of account `p` for the person (its short address if unknown). */
function libraryName(p) {
  // Without a name yet: the library's short address.
  return p.library_name || `@${p.handle}`;
}

/** The address of account `p` as people read it: `olga.smiths`. */
function shortAddress(p) {
  return `${p.name}.${p.handle}`;
}

/**
 * How account `p` is named in questions and notices: its address with the library's
 * name (never the name alone: a browser may hold two accounts of one library).
 */
function accountName(p) {
  return p.library_name ? `${shortAddress(p)} (${p.library_name})` : shortAddress(p);
}

/** Leaves a line for the next page naming account `p`, added beside others. */
async function sayAdded(p) {
  if ((await store.accounts()).length > 1) {
    setFlash(`Now as ${shortAddress(p)}`);
  }
}

/** " Now as olga.smiths." for the account active after another one went, or "". */
async function nowAs() {
  const p = await store.current().catch(() => null);
  return p ? ` Now as ${shortAddress(p)}.` : "";
}

/**
 * Forgets account `p` here because the hub no longer knows its token (signed out,
 * removed, left or expired: the hub does not say which), with the one message, and
 * reloads as the last used of the other accounts.
 */
async function dropAccount(p) {
  await store.forget(p).catch((e) => console.error(e));
  setFlash(`This device is no longer signed in as ${accountName(p)}: it was signed out, or the account was removed or expired. Sign in again if you still belong to it.${await nowAs()}`, { error: true });
  location.reload();
}

// Offline: the Service Worker keeps the app and the books read here. A new version
// of the app (after the hub was upgraded) is switched to on the shelf page only,
// which then reloads; an open book keeps the version it was opened with.
// The worker's registration, or null (none in this browser, or it failed).
const registered = "serviceWorker" in navigator
  ? navigator.serviceWorker.register(`${base}/sw.js`, { scope: `${base}/` }).catch((e) => {
    console.error(e);
    return null;
  })
  : Promise.resolve(null);
if ("serviceWorker" in navigator) {
  registered.then((registration) => {
    if (!registration || route !== "/" || !navigator.serviceWorker.controller) {
      return;
    }
    navigator.serviceWorker.addEventListener("controllerchange", () => location.reload(), { once: true });
    // Asked again while one waits (a busy old version may not let go at once).
    const ask = () => {
      if (registration.waiting) {
        registration.waiting.postMessage("activate");
        setTimeout(ask, 2000);
      }
    };
    ask();
    registration.addEventListener("updatefound", () => {
      const worker = registration.installing;
      worker.addEventListener("statechange", () => {
        if (worker.state === "installed") {
          ask();
        }
      });
    });
  }).catch((e) => console.error(e));
}

function show(...nodes) {
  const app = document.getElementById("hub-app");
  app.replaceChildren(...nodes);
}

// ---- Pairing -------------------------------------------------------------------

/** Why pairing failed, in words (the hub out of reach: the link is needed again). */
function pairingFailure(e) {
  return unreachable(e) ? "The hub cannot be reached; open the pairing link again with a connection." : e.message;
}

/**
 * Whether this page runs the hub's current app before a link's keys are used (`/pair`,
 * `/invite`, a book link with `#pair=`): an older version kept by the Service Worker
 * could misread them (it took a pairing's one-time key for an account key). A newer
 * version found on the hub is switched to first, and the page reloads into it with
 * `fragment` put back for that moment. Resolves true to go on here; false when the
 * page reloads, or when another tab keeps the old version (said with `say(title,
 * text)`: the page's message, the reading view's own on a book link).
 */
async function newestApp(fragment, say = (title, text) => show(el("h1", {}, title), ...(text ? [el("p", {}, text)] : []))) {
  const registration = await registered;
  const sw = navigator.serviceWorker;
  if (!registration || !sw.controller) {
    // Not controlled: this page and its scripts came from the hub itself.
    return true;
  }
  // Offline the check fails at once and the page goes on (the link needs the hub).
  await Promise.race([registration.update().catch(() => {}), after(5000)]);
  const pending = registration.waiting || registration.installing;
  if (!pending) {
    return true;
  }
  if (pending.state === "installing") {
    await Promise.race([
      new Promise((resolve) => pending.addEventListener("statechange", () => {
        if (pending.state !== "installing") {
          resolve();
        }
      })),
      after(30000),
    ]);
  }
  if (!registration.waiting) {
    // The new version did not install: this one is the hub's last good one.
    return true;
  }
  say("Updating the reader…");
  const switched = new Promise((resolve) => sw.addEventListener("controllerchange", () => resolve(true), { once: true }));
  // Asked again while it waits (a busy old version may not let go at once).
  const ask = () => {
    if (registration.waiting) {
      registration.waiting.postMessage("activate");
      setTimeout(ask, 2000);
    }
  };
  ask();
  if (await Promise.race([switched, after(15000, false)])) {
    history.replaceState(null, "", `${location.pathname}${location.search}#${fragment}`);
    location.reload();
    return false;
  }
  say("Close the other tabs of the reader", "A newer version of the reader is waiting while another tab keeps the old one. Close the other tabs and windows of the reader, then open the link again.");
  return false;
}

async function pairPage() {
  // The fragment holds the one-time key that opens the account's keys: out of the
  // address bar and the history at once, before anything else can see it.
  const code = location.hash.slice(1);
  history.replaceState(null, "", location.pathname);
  if (code && !(await newestApp(code))) {
    return;
  }
  if (!code) {
    const p = await store.current();
    show(...(p ? [el("h1", {}, "This device is signed in"), el("p", {}, el("a", { href: `${base}/` }, "Bookshelf"))] : signedOutHelp()));
    return;
  }
  show(el("h1", {}, "Pairing this device…"));
  try {
    await pairWithLimit(() => store.pair(code));
  } catch (e) {
    show(el("h1", {}, "This device was not paired"), el("p", { class: "error" }, pairingFailure(e)));
    return;
  }
  if (navigator.storage && navigator.storage.persist) {
    // Asks the browser to keep the books and keys when space runs low.
    navigator.storage.persist().catch(() => {});
  }
  await sayAdded(await store.current());
  location.replace(`${base}/`);
}

/**
 * Runs `pairing` (a `store.pair` call); at the device limit lists the account's
 * devices to remove one, and pairs again. Resolves when paired, rejects otherwise.
 */
function pairWithLimit(pairing) {
  return pairing().catch((e) => {
    if (!(e instanceof store.PairingLimit)) {
      throw e;
    }
    return new Promise((resolve, reject) => {
      const list = el("ul", { class: "devices" });
      for (const d of e.devices) {
        const remove = el("button", { type: "button" }, "Remove");
        remove.addEventListener("click", () => {
          e.retry(d.id).then(resolve, (again) => (again instanceof store.PairingLimit ? reject(new Error(again.message)) : reject(again)));
        });
        list.append(el("li", {}, el("span", {}, d.name || "A device"), " ", remove));
      }
      show(el("h1", {}, "Remove a device first"), el("p", {}, e.message), list);
    });
  });
}

// ---- Shelf ---------------------------------------------------------------------

/**
 * When the book of `position` (a position record) was marked finished (Unix seconds),
 * or null. A record from before 0.23 has no `finished_at`: it counts as finished at
 * its `updated_at` when it reached the end (progress 1000, the old mark).
 */
function finishedAt(position) {
  if (!position) {
    return null;
  }
  if (Object.prototype.hasOwnProperty.call(position, "finished_at")) {
    return Number.isFinite(position.finished_at) ? position.finished_at : null;
  }
  return position.progress >= 1000 && Number.isFinite(position.updated_at) ? position.updated_at : null;
}

/**
 * Marks the book of shelf `item` finished, or unmarks it: its position record gets
 * `finished_at` (now, or null) and a new `updated_at`, the progress and the place stay.
 * Goes out with the next push (kept in the outbox while offline).
 */
async function setFinished(item, finished) {
  const p = item.account;
  const id = c.contentId(c.unbase64url(item.content_key));
  const position = await store.get(p, "position", id);
  if (!position) {
    return;
  }
  position.finished_at = finished ? now() : null;
  position.updated_at = changedAt(position);
  await store.write(p, "position", id, position);
}

/**
 * Removes the book of shelf `item` from the Bookshelf: a delivered book is released, an
 * own shelf entry deleted (on every device of the account at their next sync; the
 * library takes its copy off the hub), this device's book file copy goes at once.
 * Asks first.
 */
async function removeFromShelf(item) {
  const title = item.title || "Untitled";
  if (!confirm(`Remove “${title}” from your Bookshelf? Your bookmarks and quotes stay in the library.`)) {
    return false;
  }
  const p = item.account;
  await store.takeOff(p, c.unbase64url(item.content_key));
  await store.dropCopies(p, (copy) => copy.content_key === item.content_key).catch((e) => console.error(e));
  return true;
}

/**
 * The buttons of a book on the shelf: the finished toggle (a book with a position)
 * and, off "Currently reading", Remove from the Bookshelf. `changed` redraws the
 * shelf after a change.
 */
function bookActions(item, reading, changed) {
  const actions = el("span", { class: "hub-book-actions" });
  if (item.position) {
    const finished = finishedAt(item.position) !== null;
    const title = finished ? "Finished: press to unmark" : "Mark as finished";
    const toggle = el("button", {
      type: "button",
      class: "icon-button finished-toggle hub-finished",
      "aria-pressed": String(finished),
      title,
      "aria-label": title,
    });
    // A finished book shows a double check mark (in the accent color, style.css).
    toggle.append(icon(finished ? "i-done-all" : "i-done"));
    toggle.addEventListener("click", async () => {
      toggle.disabled = true;
      await setFinished(item, !finished);
      changed(item.account);
    });
    actions.append(toggle);
  }
  if (!reading) {
    const title = "Remove from the Bookshelf";
    const trash = el("button", { type: "button", class: "icon-button hub-remove", title, "aria-label": title });
    trash.append(icon("i-delete"));
    trash.addEventListener("click", async () => {
      trash.disabled = true;
      if (await removeFromShelf(item)) {
        changed(item.account);
      } else {
        trash.disabled = false;
      }
    });
    actions.append(trash);
  }
  return actions;
}

function bookItem(item) {
  // A book on the shelf as files only opens from a copy on this device.
  const target = item.copy ? item.copy.publication : (item.kind === "file" ? null : (item.kept || item.publication));
  const link = target
    ? el("a", { href: `${base}/r/${target}` }, item.title || "Untitled")
    : el("strong", {}, item.title || "Untitled");
  const li = el("li", { class: "hub-book" }, link);
  if (item.authors) {
    li.append(el("span", { class: "muted" }, item.authors));
  }
  if (!target) {
    li.append(el("span", { class: "muted hub-file-hint" }, "Open its book file on this device"));
  }
  return li;
}

/** A notice above the shelf, with a button that dismisses it if `dismiss` is given. */
function notice(text, { error = false, action = null, dismiss = null } = {}) {
  const node = el("div", { class: `notice hub-notice${error ? " error" : ""}`, role: "status" }, el("span", {}, text));
  if (action) {
    node.append(" ", action);
  }
  if (dismiss) {
    const button = el("button", { type: "button", class: "hub-notice-dismiss" }, "Dismiss");
    button.addEventListener("click", async () => {
      button.disabled = true;
      await dismiss();
      node.remove();
    });
    node.append(" ", button);
  }
  return node;
}

/**
 * The page's title for screen readers and the tabs Bookshelf | Showcase above the
 * page (styled as the library's Authors | Folders switch, `.modes`). `current` is
 * "shelf" or "showcase". `title` null leaves the title out (a page with its own).
 */
function pageTabs(current, { title = current === "shelf" ? "Bookshelf" : "Explore" } = {}) {
  const nav = el("nav", { class: "modes hub-tabs", "aria-label": "Pages" });
  // Mail (V3 Phase 53) with the number not read yet from what is kept here.
  const tabs = [["shelf", "Bookshelf", `${base}/`], ["showcase", "Explore", `${base}/showcase`], ["mail", "Mail", `${base}/mail`]];
  for (const [name, text, href] of tabs) {
    const a = el("a", { href }, text);
    if (name === "mail") {
      a.dataset.mailTab = "";
    }
    if (name === current) {
      a.className = "active";
      a.setAttribute("aria-current", "page");
    }
    nav.append(a);
  }
  setTimeout(() => mail.refreshTab().catch(() => {}), 0);
  return title === null ? [nav] : [el("h1", { class: "visually-hidden" }, title), nav];
}

/**
 * A list of the shelf under its heading, which folds it (V3 Phase 56.5): open unless it
 * was folded on this device. app.js keeps what is pressed (`shelfgauge-folded`).
 */
function shelfList(name, title, books) {
  const folded = (localValue("shelfgauge-folded") || "").split(",").includes(name);
  return el("details", { class: "shelf-fold", "data-fold": name, ...(folded ? {} : { open: "" }) },
    el("summary", {}, el("h2", {}, title), " ", el("span", { class: "fold-count" }, String(books.length))),
    el("ul", { class: "hub-books" }, ...books));
}

/**
 * Draws the shelf: "Currently reading" (a position and no finished mark), the rest
 * "On the shelf". `changed(p)` runs after a book's finished mark or removal changed
 * account `p` here.
 */
function renderShelf(items, status, { head = [], changed = () => {} } = {}) {
  const reading = items
    .filter((i) => i.position && finishedAt(i.position) === null)
    .sort((a, b) => b.position.updated_at - a.position.updated_at);
  const rest = items
    .filter((i) => !reading.includes(i))
    .sort((a, b) => (a.title || "").localeCompare(b.title || ""));
  const nodes = [...pageTabs("shelf"), ...head];
  if (status) {
    nodes.push(el("p", { class: "muted hub-sync", role: "status" }, status));
  }
  nodes.push(openFileForm());
  if (!items.length) {
    nodes.push(el("p", { class: "hint" }, "No books yet. Open a book link your library sent you, or a book file (.sgbook) downloaded from your library with Open file, the folder at the top. The library's admin sends books with Read on phone on a book's page."));
  }
  // The "from <library>" labels drawn: [item, label], linked to their cards below.
  const fromLabels = [];
  const item = (i) => {
    const li = bookItem(i);
    // The library it came from (at the left), the percentage and the buttons (at the
    // right): a line of their own, whatever the length of the title.
    const row = el("div", { class: "hub-book-row" });
    // The library's name now (`shelfItems`), not the one kept with the book when it
    // came, so a rename or a name taken away shows on every book.
    if (i.account) {
      const from = el("span", { class: "muted hub-book-from" }, `from ${i.library}`);
      fromLabels.push([i, from]);
      row.append(from);
    }
    if (i.position && Number.isFinite(i.position.progress)) {
      row.append(el("span", { class: "muted hub-progress" }, `${Math.min(Math.floor(i.position.progress / 10), 100)} %`));
    }
    row.append(bookActions(i, reading.includes(i), changed));
    li.append(row);
    return li;
  };
  if (reading.length) {
    nodes.push(shelfList("reading", "Currently reading", reading.map(item)));
  }
  if (rest.length) {
    const books = rest.map(item);
    // Alone, the list has no heading, so nothing to fold it with.
    nodes.push(reading.length ? shelfList("shelf", "On the shelf", books) : el("ul", { class: "hub-books" }, ...books));
  }
  show(...nodes);
  linkCatalogBooks(fromLabels);
}

/**
 * Turns the "from <library>" labels of the books in the catalog this device keeps of
 * their library into links to their cards in Explore, once the shelf is drawn (the
 * catalog opens in the background; a book outside Explore keeps a plain label).
 */
async function linkCatalogBooks(labels) {
  const byAccount = new Map();
  for (const [item, label] of labels) {
    if (item.account && item.content_key) {
      const list = byAccount.get(item.account.account) || [];
      list.push([item, label]);
      byAccount.set(item.account.account, list);
    }
  }
  for (const list of byAccount.values()) {
    const account = list[0][0].account;
    try {
      const found = await inCatalog(account, list.map(([item]) => item));
      for (const [item, label] of list) {
        if (found.has(item.content_key) && label.isConnected) {
          const a = el("a", { class: "hub-book-from", href: await cardUrl(item), title: "This book in Explore" }, label.textContent);
          label.replaceWith(a);
        }
      }
    } catch (e) {
      console.error(e);
    }
  }
}

/** The shelf of account `p` with each book's book file copy here. */
async function shelfItems(p) {
  const items = await store.shelf(p);
  const copies = await store.copies(p).catch(() => []);
  for (const item of items) {
    // A copy another library shares (V3 Phase 52) names that library: as the access to
    // it does now, or as it was called when the book came.
    if (item.kind === store.LENT_KIND) {
      const lender = item.from ? await access.accessOf(p, item.from) : null;
      item.library = (lender && (lender.name || lender.address)) || item.from_name || "Another library";
    } else {
      item.library = libraryName(p);
    }
    item.account = p;
    // The newest copy of the book.
    item.copy = copies
      .filter((copy) => copy.content_key === item.content_key)
      .sort((a, b) => b.imported_at - a.imported_at)[0] || null;
    item.kept = item.kind === "file" ? null : await keptCopy(p, item);
  }
  return items;
}

/**
 * Brings account `p` up to date: pushes, pulls, takes new library keys, drops the
 * copies of books that left its shelf; then what waits of the other accounts goes out
 * (`sendOthers`). The account as stored now.
 */
async function syncAccount(p) {
  try {
    await store.push(p);
  } catch (e) {
    // Suspended: the changes wait in the outbox, reading goes on.
    if (!(e instanceof store.Suspended)) {
      throw e;
    }
  }
  await store.pull(p);
  // Answers of other libraries to this person's requests (V3 Phase 50).
  await access.absorb(p).catch((e) => console.error(e));
  // Letters (V3 Phase 53): the mail key on the hub, the letters delivered taken in.
  await mail.publishKey(p).catch((e) => console.error(e));
  await mail.absorb(p).catch((e) => console.error(e));
  // Notes of an older generation of the personal key held here move to the newest.
  if (await store.moveOlder(p).catch(() => 0)) {
    store.push(p).catch(() => {});
  }
  await store.refreshReads(p).catch(() => {});
  p = await store.takeLibraryKeys(p);
  const shelved = new Set((await store.shelf(p)).map((i) => i.content_key));
  await store.dropCopies(p, (copy) => !shelved.has(copy.content_key)).catch((e) => console.error(e));
  sendOthers(p).catch((e) => console.error(e));
  return p;
}

/**
 * Sends what waits here of the accounts other than `p` (marks made offline before a
 * switch, V3 Phase 53.3). Only sending, and only when something waits: an account that
 * is not active is not synced, so that the hub is not shown at every visit that the
 * accounts are one person's. An account the hub no longer knows stays until it is
 * switched to.
 */
async function sendOthers(p) {
  if (store.replaced()) {
    return; // The tab of the active account does it.
  }
  for (const a of await store.accounts()) {
    if (a.account !== p.account && await store.waiting(a).catch(() => 0)) {
      await store.push(a).catch(() => {});
    }
  }
}

/**
 * Drops the downloaded blobs (and offline marks) of publications no account here has
 * on its shelf. A book kept whole here whose shelf item moved to a new publication
 * (the library sent it again for another device, Phase 31.6) stays until the new one
 * is here as a whole: it opens in its place (`keptCopy`).
 */
async function dropUnshelved(all) {
  const kept = new Set();
  const marked = [];
  for (const a of all) {
    const shelf = await store.shelf(a).catch(() => []);
    const marks = await store.offlineMarks(a).catch(() => new Map());
    marked.push([a, marks]);
    const current = new Map(shelf.map((i) => [i.content_key, i.publication]));
    for (const i of shelf) {
      kept.add(i.publication);
    }
    for (const [id, key] of marks) {
      const now = key === null ? undefined : current.get(key);
      if (now !== undefined && now !== id && !marks.has(now)) {
        kept.add(id);
      }
    }
  }
  await store.dropBlobs((id) => !kept.has(id)).catch((e) => console.error(e));
  for (const [a, marks] of marked) {
    const gone = [...marks.keys()].filter((id) => !kept.has(id));
    if (gone.length) {
      await store.forgetMarks(a, gone).catch((e) => console.error(e));
    }
  }
}

/**
 * The publication kept whole here of shelf item `item` of account `p` in place of its
 * own (an earlier publication of the same book), or null: none, or its own is here.
 */
async function keptCopy(p, item) {
  const marks = await store.offlineMarks(p).catch(() => new Map());
  if (marks.has(item.publication)) {
    return null;
  }
  const found = [...marks].find(([id, key]) => id !== item.publication && key === item.content_key);
  return found ? found[0] : null;
}

/** The notices of account `p`: a new device, a password changed elsewhere. */
async function accountNotices(p) {
  const nodes = [];
  try {
    for (const d of await account.newDevices(p)) {
      nodes.push(notice(`New device added to your account ${accountName(p)}: ${d.name || "an unnamed device"} — not you? Remove it in My account.`, {
        error: true,
        action: el("a", { href: `${base}/device#devices-${p.account}` }, "My account"),
        dismiss: () => account.seeDevices(p),
      }));
    }
  } catch (e) {
    if (e instanceof store.Unpaired) {
      throw e;
    }
  }
  const info = await store.api("account", {}, p.token).then((r) => (r.ok ? r.json() : null)).catch(() => null);
  if (info && Number.isFinite(info.delete_at)) {
    nodes.push(notice(`${libraryName(p)} will delete your account ${shortAddress(p)} on ${deviceDate(info.delete_at)}: export your data before then.`, {
      error: true,
      action: el("a", { href: `${base}/device#keys-${p.account}` }, "My account"),
    }));
  }
  // Without a password (the library's own account) there is no bundle to ask about.
  const keys = info && info.has_password !== false ? await account.keyState(p).catch(() => null) : null;
  const changed = await account.passwordNotice(p);
  const afterReset = Boolean(changed && changed.via === "reset" && store.hasPersonal(p));
  // After a reset, setting a new password here seals the generations too.
  if (!afterReset && keys && store.hasPersonal(p) && store.generations(p).some((g) => !(keys.generations || []).includes(g))) {
    nodes.push(notice("This device holds notes your password does not open yet: keep them in My account (Keep older notes), or they stay on this device only.", {
      action: el("a", { href: `${base}/device#keys-${p.account}` }, "My account"),
    }));
  } else if (!afterReset && keys && (keys.generations || []).some((g) => !store.generations(p).includes(g))) {
    nodes.push(notice("Your password opens notes this device does not hold yet: get them in My account (Get my notes here).", {
      action: el("a", { href: `${base}/device#keys-${p.account}` }, "My account"),
    }));
  }
  if (afterReset) {
    nodes.push(notice(`The password of ${accountName(p)} was reset. Set a new password on this device, so that your notes are sealed under a password only you know.`, {
      error: true,
      action: el("a", { href: `${base}/device#keys-${p.account}` }, "Set a new password"),
    }));
  } else if (changed) {
    const how = changed.via === "reset" ? `with a link from ${libraryName(p)}` : changed.via === "library" ? "on the library's computer" : changed.via === "recovery" ? "with your recovery code" : "on another device";
    nodes.push(notice(`The password of ${accountName(p)} was changed ${how} — not you? Ask the library's admin to reset it and sign out all devices.`, {
      error: true,
      dismiss: () => account.seePasswordChange(p),
    }));
  }
  return nodes;
}

async function shelfPage() {
  acceptDrops();
  const all = await store.accounts();
  const head = [];
  if (!all.length) {
    show(...signedOutHelp());
    return;
  }
  let p = await store.current();
  let status = "Updating…";
  // A finished mark or a removal made here: drawn at once, pushed in the background
  // (kept in the outbox while offline), the removed book's downloaded blobs dropped.
  const changed = async (a) => {
    await dropUnshelved(all);
    redraw();
    store.push(a).catch((e) => {
      if (!unreachable(e) && !(e instanceof store.HubFull) && !(e instanceof store.Unpaired)) {
        console.error(e);
      }
    });
  };
  const redraw = async () => renderShelf(await shelfItems(p), status, { head, changed });
  await redraw();
  // Back from a book (the page kept by the browser): the positions read meanwhile.
  addEventListener("pageshow", (event) => {
    if (event.persisted) {
      redraw().catch((e) => console.error(e));
    }
  });
  status = "";
  try {
    p = await syncAccount(p);
    head.push(...await accountNotices(p));
  } catch (e) {
    if (e instanceof store.Unpaired) {
      await dropAccount(p);
      return;
    }
    if (e instanceof store.HubFull) {
      status = "The hub is full: your marks wait on this device.";
    } else {
      if (!unreachable(e)) {
        console.error(e);
      }
      status = "Offline: showing the books as of the last update. Books saved on this device open.";
    }
  }
  await dropUnshelved(all);
  await redraw();
  if (!status) {
    startAhead();
  }
}

// ---- Book files ----------------------------------------------------------------

/** The status line of opening a file (kept across shelf redraws). */
let fileStatus = null;

/**
 * "Open file": a button in the top bar of the Bookshelf, next to the avatar, for the
 * file picker (and drag and drop on the page); on the page the picker's input and the
 * status line of opening a file (empty, so hidden, until a file is opened).
 */
function openFileForm() {
  const input = el("input", { type: "file", accept: bookfile.ACCEPT, hidden: "", class: "hub-file-input" });
  input.addEventListener("change", () => {
    if (input.files && input.files[0]) {
      openBookFile(input.files[0]);
    }
    input.value = "";
  });
  const account = document.querySelector(".topbar .account-link");
  if (account && !document.querySelector(".topbar .hub-open-file")) {
    const title = "Open file: a book file (.sgbook) downloaded from your library";
    const button = el("button", { type: "button", class: "icon-button hub-open-file", title, "aria-label": "Open file" });
    button.append(icon("i-open"));
    // The input of the shelf drawn last.
    button.addEventListener("click", () => document.querySelector(".hub-file-input")?.click());
    account.before(button);
  }
  const status = el("p", { class: "hub-file-status", role: "status" });
  drawFileStatus(status);
  return el("div", { class: "hub-open" }, input, status);
}

/** An icon of the page's symbols (partials/symbols.html). */
function icon(id) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", "icon");
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", `#${id}`);
  svg.append(use);
  return svg;
}

/** The check mark drawn in a checked box (the lists' `#i-check`). */
function checkMark() {
  const svg = icon("i-check");
  svg.setAttribute("class", "check-mark");
  return svg;
}

function setFileStatus(text, error = false, action = null) {
  fileStatus = text ? { text, error, action } : null;
  const status = document.querySelector(".hub-file-status");
  if (status) {
    drawFileStatus(status);
  }
}

/** Draws `fileStatus` into its line on the page. */
function drawFileStatus(status) {
  const { text, error, action } = fileStatus || { text: "", error: false, action: null };
  // Without a text empty, so hidden (hub.css).
  status.replaceChildren(...(text ? [text] : []), ...(action ? [" ", action] : []));
  status.classList.toggle("error", error);
}

/**
 * Opens a book file: keeps a copy here for this page's account and opens the book. A
 * file of another account's library opens only after a switch the person asks for (V3
 * Phase 53.3): `switched` is the account then.
 */
async function openBookFile(file, switched = null) {
  const p = switched || await store.current();
  if (!p) {
    show(...signedOutHelp());
    return;
  }
  setFileStatus(`Opening ${file.name}…`);
  try {
    const { publication } = await bookfile.importFile(file, p);
    setFileStatus("");
    location.assign(`${base}/r/${publication}`);
  } catch (e) {
    if (e instanceof bookfile.OtherAccount) {
      const other = e.account;
      const open = el("button", { type: "button" }, "Switch and open");
      open.addEventListener("click", async () => {
        open.disabled = true;
        const next = await makeActive(other.account);
        open.disabled = false;
        if (next) {
          setFlash(`Now as ${shortAddress(next)}`);
          await openBookFile(file, next);
        }
      });
      setFileStatus(`This book file is for ${accountName(other)}.`, false, open);
      return;
    }
    if (!(e instanceof bookfile.BookFileError)) {
      console.error(e);
    }
    const text = e instanceof bookfile.BookFileError ? e.message : "The book file could not be opened.";
    if (switched) {
      // This page still shows the shelf of the account left.
      setFlash(`${text} Now as ${shortAddress(switched)}.`, { error: true });
      location.assign(`${base}/`);
      return;
    }
    setFileStatus(text, true);
  }
}

/** Drag and drop of a book file anywhere on the shelf page. */
function acceptDrops() {
  document.addEventListener("dragover", (event) => {
    if (event.dataTransfer && Array.from(event.dataTransfer.types).includes("Files")) {
      event.preventDefault();
      event.dataTransfer.dropEffect = "copy";
    }
  });
  document.addEventListener("drop", (event) => {
    const file = event.dataTransfer && event.dataTransfer.files[0];
    if (file) {
      event.preventDefault();
      openBookFile(file);
    }
  });
}

// ---- This device ---------------------------------------------------------------

/** `n` bytes for people: "1.4 MB". */
function formatBytes(n) {
  if (!Number.isFinite(n)) {
    return "unknown";
  }
  const units = ["bytes", "KB", "MB", "GB", "TB"];
  let unit = 0;
  while (n >= 1000 && unit < units.length - 1) {
    n /= 1000;
    unit += 1;
  }
  return unit === 0 ? `${n} bytes` : `${n.toFixed(n < 10 ? 1 : 0)} ${units[unit]}`;
}

/** How long ago `ms` was: "just now", "5 minutes ago", or the date. */
function ago(ms) {
  const minutes = Math.floor((Date.now() - ms) / 60000);
  if (minutes < 1) {
    return "just now";
  }
  if (minutes < 60) {
    return minutes === 1 ? "a minute ago" : `${minutes} minutes ago`;
  }
  const hours = Math.floor(minutes / 60);
  if (hours < 24) {
    return hours === 1 ? "an hour ago" : `${hours} hours ago`;
  }
  return new Date(ms).toLocaleDateString();
}

/** `n` of `max` ("3 of 5"; no limit when `max` is 0). */
function ofQuota(n, max, format = String) {
  return max ? `${format(n)} of ${format(max)}` : format(n);
}

/** A `dl` of [term, description] pairs; a description may be a node. */
function facts(pairs) {
  const dl = el("dl", { class: "facts settings-facts" });
  for (const [term, description] of pairs) {
    dl.append(el("dt", {}, term), el("dd", {}, description));
  }
  return dl;
}

/** A link for an operator contact (an e-mail address or an https URL), else text. */
function contactNode(contact) {
  if (/^https:\/\/\S+$/.test(contact)) {
    return el("a", { href: contact, rel: "noopener" }, contact);
  }
  if (/^[\w.+-]+@[\w-]+(\.[\w-]+)+$/.test(contact)) {
    return el("a", { href: `mailto:${contact}` }, contact);
  }
  return contact;
}

/** The operator's message in `GET /api/info` (`hub notice`), if any. */
function hubNotice(info) {
  const n = info && info.notice;
  return n && typeof n.text === "string" && n.text && Number.isFinite(n.at) ? n : null;
}

/** What the operator suspended for account `p` (`library`, `account`), or null. */
async function suspension(p) {
  const response = await store.api("account", {}, p.token).catch(() => null);
  if (!response || !response.ok) {
    return null;
  }
  const body = await response.json().catch(() => ({}));
  return body.suspended === "library" || body.suspended === "account" ? body.suspended : null;
}

/**
 * A folded section of My account (V3 Phase 56.5), as the program's settings pages have
 * them: `heading` is `h2` or `h3`, `nodes` what it holds. Returns the section with
 * `state(text, warn)`, which says on its line how things stand.
 */
function foldSection(id, heading, title, nodes, cls = "") {
  const state = el("span", { class: "fold-state", hidden: "" });
  const section = el("details", { class: `settings-section fold ${cls}`.trim(), id },
    el("summary", {}, el(heading, {}, title), " ", state), ...nodes);
  return {
    section,
    state: (text, warn = false) => {
      state.textContent = text;
      state.hidden = !text;
      state.classList.toggle("warn", warn);
    },
  };
}

/**
 * Opens the section a link to this page names, once it is drawn: `/device#keys-3`, or
 * `/device#mail` whatever the account.
 */
function openNamedSection() {
  const name = location.hash.slice(1);
  const section = name && (document.getElementById(name) || document.querySelector(`details[id^="${CSS.escape(name)}-"]`));
  if (section && section.matches("details.fold")) {
    section.open = true;
    section.scrollIntoView();
  }
}

/** The hub's address, version, operator and terms (shown paired or not). */
function hubSection(info) {
  const operator = info && typeof info.operator === "object" && info.operator ? info.operator : {};
  const pairs = [
    ["Address", `${location.origin}${base}/`],
    ["Version", info && typeof info.version === "string" ? info.version : "unknown (offline)"],
  ];
  if (typeof operator.name === "string" && operator.name) {
    pairs.push(["Run by", operator.name]);
  }
  if (typeof operator.contact === "string" && operator.contact) {
    pairs.push(["Contact", contactNode(operator.contact)]);
  }
  if (operator.terms === true) {
    const version = typeof operator.terms_version === "string" && operator.terms_version ? ` (version ${operator.terms_version})` : "";
    pairs.push(["Terms of use", el("span", {}, el("a", { href: `${base}/terms` }, "Read the terms"), version)]);
  }
  const message = hubNotice(info);
  if (message) {
    pairs.push(["From the operator", `${message.text} (${new Date(message.at * 1000).toLocaleDateString()})`]);
  }
  const fold = foldSection("hub", "h2", "Hub", [facts(pairs)], "hub-device-hub");
  fold.state(message ? "a message from the operator" : location.host, Boolean(message));
  return fold.section;
}

/** A password field with its label. */
function passwordField(label, autocomplete = "current-password") {
  const input = el("input", { type: "password", autocomplete, required: "" });
  return { input, node: el("label", { class: "field" }, el("span", {}, label), input) };
}

/** A text field with its label. */
function textField(label, value = "", attrs = {}) {
  const input = el("input", Object.assign({ type: "text", autocomplete: "off", spellcheck: "false" }, attrs));
  input.value = value;
  return { input, node: el("label", { class: "field" }, el("span", {}, label), input) };
}

/**
 * A small form: `fields` (from passwordField/textField), a submit button and a status
 * line; `action()` returns a message for the person, or throws one.
 */
function smallForm(title, fields, button, action, { danger = false, username = null } = {}) {
  const status = el("p", { class: "hub-form-status", role: "status" });
  const submit = el("button", { type: "submit", class: danger ? "danger" : "" }, button);
  // The account's address for password managers (and the browser's form checks).
  const user = username ? [el("input", { type: "text", autocomplete: "username", value: username, hidden: "", tabindex: "-1", "aria-hidden": "true" })] : [];
  const form = el("form", { class: "hub-form" }, ...(title ? [el("h3", {}, title)] : []), ...user, ...fields.map((f) => f.node), submit, status);
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    submit.disabled = true;
    status.classList.remove("error");
    status.textContent = "Working…";
    // Argon2 blocks this page for a moment on a phone: paint first.
    window.sgLog?.("form", button);
    await new Promise((r) => requestAnimationFrame(() => setTimeout(r, 0)));
    window.sgLog?.("form painted");
    try {
      status.textContent = (await action()) || "Done.";
      window.sgLog?.("form done");
    } catch (e) {
      if (!(e instanceof account.Refused) && !unreachable(e)) {
        console.error(e);
      }
      status.textContent = unreachable(e) ? "The hub cannot be reached; try again with a connection." : e.message;
      status.classList.add("error");
    }
    submit.disabled = false;
  });
  return form;
}

/**
 * A person's full address, `name.library@hub` (this page's hub): what they sign in
 * with, see as their own and pass on.
 */
function fullAddress(name, handle) {
  return `${name}.${handle}@${account.hubName()}`;
}

/** The profile colours, in the library's order. */
const PROFILE_COLORS = ["Teal", "Orange", "Purple", "Green", "Red", "Blue", "Brown", "Pink"];

/**
 * How account `p`'s person appears in their library: the display name (any script)
 * and the colour, sent as the `profile` record (the library renames the profile).
 */
async function appearanceForm(p) {
  const current = await store.get(p, "profile", "profile").catch(() => null);
  const display = textField("Name", (current && current.display_name) || p.name, { maxlength: "32", autocomplete: "nickname" });
  const color = el("select", {});
  PROFILE_COLORS.forEach((label, n) => color.append(el("option", { value: String(n) }, label)));
  if (current && Number.isInteger(current.color)) {
    color.value = String(current.color);
  }
  const colorField = { input: color, node: el("label", { class: "field" }, el("span", {}, "Colour"), color) };
  return smallForm("How you appear", [display, colorField], "Save", async () => {
    const name = display.input.value.trim();
    if (!name) {
      throw new account.Refused("Give a name: any letters, as you like to be called.", "bad_request");
    }
    await account.setAppearance(p, name, Number(color.value));
    return "Saved: your library shows it once its computer is on.";
  });
}

/**
 * Add a device (V3 Phase 42): asks the password, then shows a QR code and a link that
 * hand this device's keys to a new one for 10 minutes, once. The code is made here:
 * the link's fragment never reaches the hub.
 */
async function addDeviceForm(p) {
  const info = await store.api("account", {}, p.token).then((r) => (r.ok ? r.json() : null)).catch(() => null);
  const hasPassword = !info || info.has_password !== false;
  const pw = passwordField("Your password");
  const shown = el("div", { class: "hub-pairing" });
  const fields = hasPassword ? [pw] : [];
  const form = smallForm("Add a device", fields, "Show the code", async () => {
    const { link, expires_at: expires } = await account.addDevice(p, hasPassword ? pw.input.value : null);
    pw.input.value = "";
    const wasm = await account.wasm();
    const qr = wasm.qrSvg(link, "QR code that adds a device");
    const code = el("div", { class: "qr-code" });
    // The SVG made by the core from the link alone (no markup of the hub's).
    code.innerHTML = qr || "";
    const until = new Date(expires * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    shown.replaceChildren(
      code,
      el("p", {}, "Scan it with the new device’s camera, or open this link there:"),
      el("p", { class: "hub-pairing-link" }, el("code", {}, link)),
      el("p", { class: "muted" }, `It works once, until ${until}. The new device gets your keys and your notes without your password; keep the code to yourself.`));
    return "Open it on the new device.";
  }, { username: `${fullAddress(p.name, p.handle)}` });
  return el("div", { class: "hub-add-device" }, form, shown);
}

/**
 * This device's name as the device list shows it: the one kept with account `p` from
 * the last list (sealed on the hub, opened here), else the browser's own.
 */
function thisDeviceName(p) {
  if (p.device_label === undefined || p.device_label === null) {
    return store.deviceName();
  }
  return p.device_label || "A device without a name";
}

// The dates of the device list, the same on every device (the app's language).
const DEVICE_DATE = new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short", year: "numeric" });

/** A day of the device list: today, yesterday, or `27 Nov 2026`. */
function deviceDay(seconds) {
  const day = (d) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const then = new Date(seconds * 1000);
  const days = Math.round((day(new Date()) - day(then)) / 86400000);
  return days === 0 ? "today" : days === 1 ? "yesterday" : DEVICE_DATE.format(then);
}

/**
 * The list of account `p`'s `devices`, as the reading view's lists of quotes and
 * notes: a checkbox on each, a line of actions over them (Select all, Rename,
 * Remove) acting on the checked ones. Rename only for this device (a device names
 * only itself), its form under it; Remove for the other devices, with one password
 * for all (not the owner's: those are removed on the library's computer). This device
 * first, the others by their last visit; equal names numbered. `refresh` lists them
 * again.
 */
function deviceList(p, devices, refresh, hasPassword = true) {
  const owner = p.role === "owner";
  const sorted = devices.slice().sort((a, b) => (b.current - a.current) || (b.last_seen_at - a.last_seen_at));
  const seen = new Map();
  const rows = sorted.map((d) => {
    const base = d.name || "";
    const n = (seen.get(base) || 0) + 1;
    seen.set(base, n);
    const label = base ? (n > 1 ? `${base} (${n})` : base) : "A device without a name";
    const box = el("input", { type: "checkbox", class: "item-select", "aria-label": `Select ${label}` });
    const li = el("li", { "data-id": String(d.id) }, box,
      checkMark(),
      el("div", { class: "device-name" },
        el("strong", { class: base ? "" : "muted" }, label),
        d.current ? el("span", { class: "badge badge-own" }, icon("i-done"), "This device") : ""),
      el("p", { class: "hint" }, `Added ${deviceDay(d.created_at)}; last seen ${deviceDay(d.last_seen_at)}.`));
    return { d, li, box, label };
  });
  const list = el("ul", { class: "annotation-links device-list" }, ...rows.map((r) => r.li));
  const all = el("input", { type: "checkbox", class: "select-all", "aria-label": "Select all", title: "Select all" });
  const allBox = el("label", { class: "select-all-box" }, all, checkMark());
  const iconButton = (name, text) => el("button", { type: "button", class: "icon-button", title: text, "aria-label": text },
    icon(name));
  const rename = iconButton("i-edit", "Rename this device");
  const remove = iconButton("i-delete", "Remove");
  const actions = el("div", { class: "list-actions" }, allBox, rename, remove);
  const below = el("div", { class: "device-confirm" });
  const checked = () => rows.filter((r) => r.box.checked);
  const named = (button, text) => {
    button.title = text;
    button.setAttribute("aria-label", text);
  };
  const sync = () => {
    const picked = checked();
    for (const r of rows) {
      r.li.classList.toggle("selected", r.box.checked);
    }
    all.checked = picked.length === rows.length;
    all.indeterminate = picked.length > 0 && picked.length < rows.length;
    named(all, all.checked ? "Clear the selection" : "Select all");
    const one = picked.length === 1 ? picked[0] : null;
    rename.disabled = !(one && one.d.current);
    named(rename, rename.disabled ? (one ? "Only this device's name can be changed here" : "Rename this device (select it)") : "Rename this device");
    const others = picked.filter((r) => !r.d.current);
    remove.disabled = owner || !others.length || others.length !== picked.length;
    named(remove, owner ? "The library's own devices are removed on the library's computer"
      : others.length !== picked.length ? "To remove this device, sign out of this account below"
        : others.length ? `Remove ${others.length === 1 ? "the selected device" : `${others.length} devices`}` : "Remove (select devices)");
  };
  list.addEventListener("change", sync);
  // As in the reading view's lists: the row's padding at the left is the box's target.
  list.addEventListener("click", (event) => {
    if (event.target.matches(".device-list > li")) {
      const box = event.target.querySelector(":scope > .item-select");
      box.checked = !box.checked;
      sync();
    }
  });
  all.addEventListener("change", () => {
    const on = all.checked;
    rows.forEach((r) => {
      r.box.checked = on;
    });
    sync();
  });
  rename.addEventListener("click", () => {
    const row = checked()[0];
    const field = el("input", { type: "text", value: row.d.name || "", maxlength: String(account.DEVICE_NAME_MAX), "aria-label": "Name", placeholder: store.deviceName() });
    const status = el("p", { class: "hub-form-status", role: "status" });
    const save = el("button", { type: "submit", class: "small primary" }, "Save");
    const cancel = el("button", { type: "button", class: "small" }, "Cancel");
    const form = el("form", { class: "device-rename" }, field, el("div", { class: "note-actions" }, save, cancel), status);
    cancel.addEventListener("click", () => form.remove());
    form.addEventListener("submit", async (event) => {
      event.preventDefault();
      save.disabled = true;
      try {
        await account.renameDevice(p, field.value);
        await refresh();
      } catch (e) {
        status.textContent = unreachable(e) ? "The hub cannot be reached; try again with a connection." : e.message;
        status.classList.add("error");
        save.disabled = false;
      }
    });
    row.li.querySelector(".device-rename")?.remove();
    row.li.append(form);
    field.focus();
  });
  remove.addEventListener("click", () => {
    const picked = checked();
    const pw = passwordField("Your password");
    const what = picked.length === 1 ? `“${picked[0].label}”` : `${picked.length} devices`;
    // An account without a password (paired only) removes without one (V3 Phase 53.4).
    const form = smallForm(`Remove ${what}?`, hasPassword ? [pw] : [], "Remove", async () => {
      const n = await account.removeDevices(p, hasPassword ? pw.input.value : null, picked.map((r) => r.d.id));
      await refresh();
      return n === 1 ? "Removed." : `${n} devices removed.`;
    }, { danger: true, username: `${fullAddress(p.name, p.handle)}` });
    const cancel = el("button", { type: "button", class: "small" }, "Cancel");
    cancel.addEventListener("click", () => below.replaceChildren());
    form.append(cancel);
    below.replaceChildren(form);
    if (hasPassword) {
      pw.input.focus();
    }
  });
  sync();
  return el("div", {}, actions, list, below,
    el("p", { class: "hint" }, "A removed device can no longer sync or fetch books; at its next connection it forgets this library’s books, marks and keys."));
}

/** A date as the devices list writes it (`5 Dec 2026`). */
function deviceDate(seconds) {
  return DEVICE_DATE.format(new Date(seconds * 1000));
}

/** Offers `text` as a file `name` to save. */
function download(name, text, type = "text/plain") {
  const url = URL.createObjectURL(new Blob([text], { type }));
  const a = el("a", { href: url, download: name });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 10000);
}

/**
 * A recovery code shown once to the person of account `p`, with **Copy** and
 * **Download**.
 */
function recoveryCodeBox(p, code) {
  const copy = el("button", { type: "button" }, "Copy");
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(code);
      copy.textContent = "Copied";
    } catch (e) {
      copy.textContent = "Select it and copy";
    }
  });
  const save = el("button", { type: "button" }, "Download");
  save.addEventListener("click", () => download(`shelfgauge-recovery-${p.name}.${p.handle}.txt`,
    account.recoveryFile(fullAddress(p.name, p.handle), code)));
  return el("div", { class: "hub-recovery-code" },
    el("p", {}, "Your recovery code:"),
    el("p", { class: "hub-pairing-link" }, el("code", {}, code)),
    el("div", { class: "hub-device-actions" }, copy, save),
    el("p", { class: "muted" }, "Keep it where only you find it: on paper, or in a password manager. With it you set a new password and keep your notes even if you forget your password and lose every device. It is shown only now."));
}

/**
 * Your keys and data in My account (V3 Phase 43): a new password after a reset, the
 * recovery code, older notes, starting anew, Export and Import. `tell(text, warn,
 * urgent)` gets how things stand; urgent: there is something to do here now.
 */
async function keysSection(p, refresh, tell) {
  const box = el("div", { class: "hub-keys" });
  const owner = p.role === "owner";
  const info = await store.api("account", {}, p.token).then((r) => (r.ok ? r.json() : null)).catch(() => null);
  const hasPassword = !info || info.has_password !== false;
  const state = hasPassword ? await account.keyState(p).catch(() => null) : null;
  const min = (await account.rules()).min_chars;
  const username = fullAddress(p.name, p.handle);
  const newPassword = (field, repeat) => {
    if ([...field.input.value].length < min) {
      throw new account.Refused(`Use at least ${min} characters; a few words are easy to remember.`, "bad_request");
    }
    if (repeat && field.input.value !== repeat.input.value) {
      throw new account.Refused("The two passwords differ.", "bad_request");
    }
  };
  const hubInfo = await store.api("info").then((r) => (r.ok ? r.json() : null)).catch(() => null);
  const expiry = hubInfo && hubInfo.limits && hubInfo.limits.expiry_days;
  if (!owner && Number.isFinite(expiry) && expiry > 0) {
    box.append(el("p", { class: "hint" }, `This hub deletes an account none of whose devices is used for ${expiry} days; opening this reader online keeps yours.`));
  }
  if (info && Number.isFinite(info.delete_at)) {
    box.append(notice(`${libraryName(p)} will delete your account ${shortAddress(p)} on ${deviceDate(info.delete_at)}. Until then you can read and export your data (below); new marks stay on this device.`, { error: true }));
  }
  const changed = await account.passwordNotice(p);
  const afterReset = Boolean(changed && changed.via === "reset" && store.hasPersonal(p));
  if (afterReset) {
    const pw = passwordField(`New password (at least ${min} characters)`, "new-password");
    const again = passwordField("Repeat it", "new-password");
    box.append(smallForm("Set a new password on this device", [pw, again], "Set password", async () => {
      newPassword(pw, again);
      p = await account.setPasswordAfterReset(p, pw.input.value);
      await account.seePasswordChange(p);
      return "Done: your notes are sealed under your new password; your other devices stay signed in.";
    }, { username }),
    el("p", { class: "hint" }, "Your password was reset with a link from the library. Its admin may know that password, so your notes are not sealed under it: set one only you know."));
  }
  const missing = state ? (state.generations || []).filter((g) => !store.generations(p).includes(g)) : [];
  // One form when both apply: Keep older notes also takes the password's generations.
  const holdsExtra = store.hasPersonal(p) && state && store.generations(p).some((g) => !(state.generations || []).includes(g));
  if (!afterReset && missing.length && !holdsExtra) {
    const pw = passwordField("Your password");
    box.append(smallForm("Get my notes here", [pw], "Get them", async () => {
      p = await account.keepOlder(p, pw.input.value);
      await refresh();
      return "Done: this device reads your notes.";
    }, { username }),
    el("p", { class: "hint" }, "Your password opens notes this device does not hold yet (a new password set on another device, or notes started anew there). Your password brings them here."));
  }
  if (!store.hasPersonal(p) && !missing.length) {
    const current = passwordField("Your password now");
    const pw = passwordField(`New password (at least ${min} characters)`, "new-password");
    box.append(
      el("p", {}, "This device does not hold your personal key: your notes, quotes, bookmarks and places are on your other devices. Add this device from one of them (My account → Add a device there), sign out here and in again with a password set on one of them, or use your recovery code (Sign in → Forgot your password)."),
      smallForm("Start my notes anew", [current, pw], "Start anew", async () => {
        newPassword(pw);
        if (!confirm("Start anew only if no other device and no recovery code hold your notes. Your older notes stay on the hub, unread, until a device that holds them comes back or you forget them. Start anew?")) {
          return "Nothing changed.";
        }
        p = await account.startAnew(p, current.input.value, pw.input.value);
        await refresh();
        return "Done: this device makes new notes. Make a new recovery code below.";
      }, { danger: true, username }));
  }
  const extraHere = store.hasPersonal(p) && state && store.generations(p).some((g) => !(state.generations || []).includes(g));
  if (!afterReset && extraHere) {
    const pw = passwordField("Your password");
    box.append(smallForm("Keep older notes", [pw], "Keep them", async () => {
      p = await account.keepOlder(p, pw.input.value);
      await refresh();
      return "Kept: your password opens them on every device now.";
    }, { username }),
    el("p", { class: "hint" }, "This device holds notes made before your password was reset or your notes started anew. Keep them, and every device you sign in on reads them; this one moves them to your current key."));
  }
  const recovery = state && state.recovery;
  if (info && Number.isFinite(info.delete_at)) {
    tell(`your account goes on ${deviceDate(info.delete_at)}`, true, true);
  } else if (afterReset) {
    tell("set a new password", true, true);
  } else if (!store.hasPersonal(p)) {
    tell("not on this device", true, true);
  } else if (extraHere) {
    tell("older notes to keep", true, true);
  } else if (missing.length) {
    tell("notes to get", true, true);
  } else if (!state) {
    // Offline, or an account without a password: the hub does not say.
    tell("");
  } else if (!recovery) {
    tell("no recovery code", true);
  } else if (!(recovery.generations || []).includes(store.generations(p)[0])) {
    tell("an old recovery code", true);
  } else {
    tell("a recovery code made");
  }
  const older = await store.olderData(p);
  if (older.count) {
    const forget = el("button", { type: "button", class: "danger" }, "Forget old data");
    forget.addEventListener("click", async () => {
      if (!confirm(`Delete ${older.count} older notes and places on the hub for good? No device here can read them; keep them instead if an old phone or a recovery code still has them.`)) {
        return;
      }
      await store.forgetOlder(p);
      await store.push(p).catch(() => {});
      await refresh();
    });
    box.append(el("p", {}, `${older.count} of your older notes and places are kept on the hub under a key this device does not hold. They count in your library's space.`),
      el("div", { class: "hub-device-actions" }, forget));
  }
  if (store.hasPersonal(p)) {
    const code = state && state.recovery;
    const newest = store.generations(p)[0];
    const status = !code ? "You have no recovery code yet."
      : !(code.generations || []).includes(newest) ? "Your recovery code does not open your newest notes: make a new one."
        : "You have a recovery code.";
    const pw = passwordField("Your password");
    const trust = el("input", { type: "checkbox" });
    // Trusted from any device: the record is there.
    const trusted = Boolean(await store.get(p, "recovery_code", "code").catch(() => null));
    if (trusted) {
      trust.checked = true;
    }
    const trustField = {
      input: trust,
      node: el("label", { class: "check" }, trust, ` Trust the code to the library: the admin of ${libraryName(p)} will be able to read your personal data (for a child, or someone who would lose any paper).`),
    };
    const shown = el("div");
    const fields = [...(hasPassword ? [pw] : []), ...(owner ? [] : [trustField])];
    box.append(el("p", { class: code ? "" : "error" }, trusted ? `${status} ${libraryName(p)} keeps a copy of it.` : status),
      smallForm("New recovery code", fields, "Make a new code", async () => {
        const made = await account.newRecoveryCode(p, hasPassword ? pw.input.value : null, { trust: !owner && trust.checked });
        pw.input.value = "";
        p = await store.account(p.account);
        shown.replaceChildren(recoveryCodeBox(p, made));
        return "Made: your old code no longer works.";
      }, { username }),
      shown);
  }
  // Export and Import.
  const exportButton = el("button", { type: "button" }, "Export personal data");
  exportButton.addEventListener("click", async () => {
    exportButton.disabled = true;
    try {
      const text = await account.exportData(p);
      download(`shelfgauge-${p.name}.${p.handle}-${new Date().toISOString().slice(0, 10)}.json`, text, "application/json");
    } finally {
      exportButton.disabled = false;
    }
  });
  const importInput = el("input", { type: "file", accept: ".json,application/json", class: "visually-hidden" });
  const importButton = el("button", { type: "button" }, "Import…");
  const importStatus = el("p", { class: "hub-form-status", role: "status" });
  importButton.addEventListener("click", () => importInput.click());
  importInput.addEventListener("change", async () => {
    const file = importInput.files[0];
    importInput.value = "";
    if (!file) {
      return;
    }
    importStatus.classList.remove("error");
    try {
      const done = await account.importData(p, await file.text());
      importStatus.textContent = `Imported from ${done.from}: ${done.changed} ${done.changed === 1 ? "record" : "records"} added or newer here.`;
    } catch (e) {
      importStatus.textContent = e instanceof store.NoPersonalKey ? e.message : e.message || String(e);
      importStatus.classList.add("error");
    }
  });
  box.append(el("div", { class: "hub-device-actions" }, exportButton, ...(store.hasPersonal(p) ? [importButton, importInput] : [])),
    importStatus,
    el("p", { class: "hint" }, `Your notes, quotes, bookmarks, places and books from files, opened on this device, as one file${(p.older || []).length || older.count ? " (only those this device can read)" : ""}. Import adds such a file to this account, in this library or another.`));
  return box;
}

/** My account for account `p`, the active one: address, devices, name, password, leaving. */
async function accountSection(p) {
  const section = el("section", { class: "hub-account" },
    el("h2", {}, shortAddress(p)),
    facts([["Library", libraryName(p)], ["Your address", `${fullAddress(p.name, p.handle)}`], ["This device", thisDeviceName(p)]]));
  const suspended = await suspension(p);
  if (suspended) {
    section.append(notice(suspended === "library"
      ? "The hub's operator suspended this library: you can read and export your data, but new marks and positions stay on this device for now."
      : "The hub's operator suspended your account: you can read and export your data, but new marks and positions stay on this device for now.", { error: true }));
  }
  const owner = p.role === "owner";
  const keysBox = el("div");
  const keys = foldSection(`keys-${p.account}`, "h3", "Your notes and keys", [keysBox]);
  const refreshKeys = async () => {
    p = (await store.account(p.account)) || p;
    keysBox.replaceChildren(await keysSection(p, refreshKeys, (text, warn = false, urgent = false) => {
      keys.state(text, warn);
      if (urgent) {
        keys.section.open = true;
      }
    }));
  };
  await refreshKeys();
  section.append(keys.section);
  const others = await access.listSection(p, { el }).catch(() => null);
  if (others) {
    const fold = foldSection(`others-${p.account}`, "h3", "Other libraries", [others]);
    fold.state(String(others.querySelectorAll("li").length));
    section.append(fold.section);
  }
  const letters = foldSection(`mail-${p.account}`, "h3", "Mail settings", []);
  letters.section.append(await mail.settingsSection(p, { el, state: letters.state }).catch(() => el("p", { class: "muted" }, "Mail settings could not be read.")));
  section.append(letters.section);
  const devicesBox = el("div", { class: "hub-devices" }, el("p", { class: "muted" }, "Asking the hub…"));
  const devicesFold = foldSection(`devices-${p.account}`, "h3", "Your devices", [devicesBox, await addDeviceForm(p)]);
  section.append(devicesFold.section);
  const fill = async () => {
    try {
      const devices = await account.devices(p);
      const info = await store.api("account", {}, p.token).then((r) => (r.ok ? r.json() : null)).catch(() => null);
      devicesBox.replaceChildren(deviceList(p, devices, fill, !info || info.has_password !== false));
      // "This device" above says what the list says, offline too next time.
      const own = devices.find((d) => d.current);
      if (own && (own.name || "") !== p.device_label) {
        p = await store.updateAccount(p, { device_label: own.name || "" });
      }
      const fact = [...section.querySelectorAll("dt")].find((dt) => dt.textContent === "This device");
      if (fact) {
        fact.nextElementSibling.textContent = thisDeviceName(p);
      }
      // A device this one has not shown yet: the list is open, as its notice says.
      const fresh = p.devices_seen ? devices.filter((d) => !d.current && !p.devices_seen.includes(d.id)).length : 0;
      devicesFold.state(fresh ? (fresh === 1 ? "a new device" : `${fresh} new devices`) : String(devices.length), fresh > 0);
      if (fresh) {
        devicesFold.section.open = true;
      }
      await account.seeDevices(p);
    } catch (e) {
      if (e instanceof store.Unpaired) {
        await dropAccount(p);
        return;
      }
      devicesBox.replaceChildren(el("p", { class: "muted" }, "Offline: the hub is not reachable."));
    }
  };
  if (owner) {
    section.append(el("p", { class: "muted" }, "This is the library's own account: its name and password are managed on the library's computer (My profile → Phone and devices), its devices there too; Add a device, under Your devices, adds one from here."));
  } else {
    const oldPw = passwordField("Current password");
    const newPw = passwordField("New password", "new-password");
    const leavePw = passwordField("Your password");
    const own = foldSection(`account-${p.account}`, "h3", "Name, password, leaving", [
      await appearanceForm(p),
      smallForm("Change your password", [oldPw, newPw], "Change password", async () => {
        const min = (await account.rules()).min_chars;
        if ([...newPw.input.value].length < min) {
          throw new account.Refused(`Use at least ${min} characters; a few words are easy to remember.`, "bad_request");
        }
        p = await account.changePassword(p, oldPw.input.value, newPw.input.value);
        return "Your password is changed; your other devices stay signed in and are told.";
      }, { username: `${fullAddress(p.name, p.handle)}` }),
      smallForm("Leave the library", [leavePw], "Leave library", async () => {
        if (!confirm(`Leave ${libraryName(p)}? Your account ${shortAddress(p)} is deleted with your marks on the hub, and this device forgets the library's books. Your address there is then not given to anyone for a long time, not to you either. Export your personal data first (Your notes and keys) to keep it.`)) {
          return "Not left.";
        }
        await account.leave(p, leavePw.input.value);
        setFlash(`You left ${libraryName(p)}: the account ${shortAddress(p)} is deleted.${await nowAs()}`);
        location.assign(`${base}/device`);
        return "Left.";
      }, { danger: true, username: `${fullAddress(p.name, p.handle)}` }),
    ]);
    section.append(own.section);
  }
  fill();
  return section;
}

/** Signs this device out as account `p`, after a question. */
async function signOut(p) {
  if (!confirm(`Sign this device out as ${accountName(p)}? Its books and marks are removed from this device; your account stays. Marks made here are sent first.`)) {
    return;
  }
  try {
    await store.forgetDevice(p);
  } catch (e) {
    const n = await store.waiting(p);
    const lost = n ? ` ${n} ${n === 1 ? "change" : "changes"} made here will be lost.` : "";
    if (!confirm(`The hub is not reachable.${lost} Sign out anyway?`)) {
      return;
    }
    await store.forgetDevice(p, { offline: true });
  }
  setFlash(`Signed out as ${accountName(p)}.${await nowAs()}`);
  location.assign(`${base}/device`);
}

/** `/device`: My account (the active one), this device's storage, the hub. */
async function devicePage() {
  if (takeSignOutAll()) {
    show(el("h1", {}, "Signing out…"));
    await signOutAll();
    return;
  }
  const info = await store.api("info").then((r) => (r.ok ? r.json() : null)).catch(() => null);
  const all = await store.accounts();
  const offlineBooks = el("span");
  const fileBooks = el("span");
  const used = el("span");
  const kept = el("span");
  const aheadSelect = el("select", { class: "hub-ahead-setting", "aria-label": "Download books ahead" },
    el("option", { value: "all" }, "All on the shelf"),
    el("option", { value: "reading" }, "Currently reading"),
    el("option", { value: "off" }, "Off"));
  aheadSelect.value = aheadSetting();
  const aheadStatus = el("p", { class: "muted hub-ahead-status", role: "status" });
  const unsent = el("p", { class: "muted hub-unsent" });
  const refreshLocal = async () => {
    // The browser's, whatever the account: a book two accounts have counts once.
    const books = new Set();
    let files = 0;
    let waiting = 0;
    for (const a of all) {
      (await store.offline(a).catch(() => new Set())).forEach((id) => books.add(id));
      files += (await store.copies(a).catch(() => [])).length;
      waiting += await store.waiting(a).catch(() => 0);
    }
    const offline = books.size;
    unsent.textContent = waiting ? "Marks and places saved on this device are sent when online." : "";
    unsent.hidden = !waiting;
    offlineBooks.textContent = String(offline);
    fileBooks.textContent = String(files);
    const storage = await store.storageInfo();
    local.state([`${offline + files} ${offline + files === 1 ? "book" : "books"}`, ...(storage.usage === null ? [] : [formatBytes(storage.usage)])].join(", "));
    used.textContent = storage.usage === null ? "unknown"
      : storage.quota ? `${formatBytes(storage.usage)} of ${formatBytes(storage.quota)} the browser allows` : formatBytes(storage.usage);
    kept.textContent = storage.persisted === null ? "unknown"
      : storage.persisted ? "yes, kept when space runs low"
      : "may be cleared when space runs low; on an iPhone or iPad, add the reader to the home screen";
  };
  const removeDownloads = el("button", { type: "button", class: "hub-device-remove" }, "Remove downloaded books");
  const localStatus = el("p", { class: "muted hub-device-local-status", role: "status" });
  const local = foldSection("local", "h2", "On this device", [
    facts([
      ["Books readable offline", offlineBooks],
      ["Opened from book files", fileBooks],
      ["Download books ahead", aheadSelect],
      ["Space used", used],
      ["Kept by the browser", kept],
    ]),
    el("p", { class: "hint" }, `New books of the shelf come to this device before you open them, while the reader is open; up to ${formatBytes(AHEAD_MAX_USAGE)} in all, a book over ${formatBytes(AHEAD_MAX_BOOK)} only when you open it, none with Data Saver on.`),
    aheadStatus,
    unsent,
    el("div", { class: "hub-device-actions" }, removeDownloads),
    localStatus,
  ], "hub-device-local");
  ahead.onChange = () => {
    aheadStatus.textContent = aheadLine();
    aheadStatus.hidden = !aheadStatus.textContent;
    if (ahead.state === "downloading" || ahead.state === "done") {
      refreshLocal().catch((e) => console.error(e));
    }
  };
  ahead.onChange();
  aheadSelect.addEventListener("change", () => {
    keepLocal(AHEAD_SETTING, aheadSelect.value);
    if (aheadSelect.value !== "off") {
      startAhead();
    }
  });
  removeDownloads.addEventListener("click", async () => {
    const again = aheadSetting() === "off" ? "" : " With Download books ahead on, they download again at the next sync: set it to Off first to keep them off this device.";
    if (!confirm(`Remove the books downloaded to this device? Books the hub still has download again when you open them (with a connection); a book the hub no longer has comes back only when your library sends it again. Books opened from book files stay.${again}`)) {
      return;
    }
    await store.removeDownloads();
    localStatus.textContent = "Downloaded books removed.";
    await refreshLocal();
  });
  const p = await store.current();
  show(
    el("h1", {}, "My account"),
    ...(p ? [await accountSection(p)] : signedOutHelp()),
    local.section,
    hubSection(info),
  );
  openNamedSection();
  await refreshLocal();
  if (all.length && aheadSetting() !== "off") {
    startAhead();
  }
}

/** Why accounts of several people do not belong in one browser. */
const ONE_PERSON = "One browser is one person: switching asks for no password, so whoever holds this device reads every account in it. Sign out of all accounts before you hand it over.";

/** Where the browser runs inside a messenger (its storage is not the browser's own). */
function inAppBrowser() {
  const ua = navigator.userAgent;
  return /FBAN|FBAV|Instagram|Line\/|Telegram|WhatsApp|; wv\)|MicroMessenger|VKClient/.test(ua);
}

function inAppNotice() {
  return inAppBrowser()
    ? notice("This page is open inside an app. Open the link in Chrome or Safari instead, so that your books stay in your browser: the menu (⋮ or ⋯) → Open in browser.", { error: true })
    : null;
}

/** `/signin`: an address and a password; at the device limit, a device to remove. */
async function signinPage(after = null) {
  const others = (await store.accounts().catch(() => [])).length > 0;
  const address = textField("Your address", "", { autocomplete: "username", placeholder: `grandma.smiths@${account.hubName()}`, inputmode: "email" });
  const pw = passwordField("Password");
  const choice = el("div", { class: "hub-device-choice" });
  let retry = null;
  const form = smallForm(null, [address, pw], "Sign in", async () => {
    let p;
    try {
      if (retry) {
        const picked = choice.querySelector("input[name=remove]:checked");
        if (!picked) {
          throw new account.Refused("Choose a device to remove.", "bad_request");
        }
        p = await retry(Number(picked.value));
      } else {
        p = await account.signIn(address.input.value, pw.input.value);
      }
    } catch (e) {
      if (e instanceof account.Refused && e.code === "device_limit" && e.devices) {
        retry = e.retry;
        choice.replaceChildren(el("p", {}, "Choose a device to remove (an old phone, a browser you no longer use):"),
          ...e.devices.map((d, n) => el("label", { class: "check" },
            el("input", Object.assign({ type: "radio", name: "remove", value: String(d.id) }, n === 0 ? { checked: "" } : {})),
            ` Device added ${new Date(d.created_at * 1000).toLocaleDateString()}, last seen ${new Date(d.last_seen_at * 1000).toLocaleDateString()}`)));
      }
      throw e;
    }
    // The page opened next syncs and shows what it has meanwhile: nothing to wait for.
    navigator.storage && navigator.storage.persist && navigator.storage.persist().catch(() => {});
    await sayAdded(p);
    location.assign(after || `${base}/`);
    return "Signed in.";
  });
  form.insertBefore(choice, form.querySelector("button"));
  show(
    el("h1", {}, others ? "Add account" : "Sign in"),
    ...[inAppNotice()].filter(Boolean),
    ...(others ? [el("p", {}, ONE_PERSON)] : []),
    el("p", {}, `With the address your library's admin gave you, like grandma.smiths@${account.hubName()}, and your password.`),
    form,
    el("p", { class: "muted" }, "Forgot your password? ", el("a", { href: `${base}/recover` }, "Use your recovery code"),
      ", or ask your library's admin for a new link (Reset hub password): your notes stay on the devices you are signed in on."),
  );
}

/** `/recover`: an address, the recovery code and a new password (S3). */
async function recoverPage() {
  const min = (await account.rules()).min_chars;
  const address = textField("Your address", "", { autocomplete: "username", placeholder: `grandma.smiths@${account.hubName()}`, inputmode: "email" });
  const code = textField("Recovery code", "", { autocomplete: "off", placeholder: "XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XX" });
  const pw = passwordField(`New password (at least ${min} characters)`, "new-password");
  const repeat = passwordField("Repeat it", "new-password");
  const choice = el("div", { class: "hub-device-choice" });
  let retry = null;
  const form = smallForm(null, [address, code, pw, repeat], "Set password", async () => {
    if ([...pw.input.value].length < min) {
      throw new account.Refused(`Use at least ${min} characters; a few words are easy to remember.`, "bad_request");
    }
    if (pw.input.value !== repeat.input.value) {
      throw new account.Refused("The two passwords differ.", "bad_request");
    }
    let p;
    try {
      if (retry) {
        const picked = choice.querySelector("input[name=remove]:checked");
        if (!picked) {
          throw new account.Refused("Choose a device to remove.", "bad_request");
        }
        p = await retry(Number(picked.value));
      } else {
        p = await account.recover(address.input.value, code.input.value, pw.input.value);
      }
    } catch (e) {
      if (e instanceof account.Refused && e.code === "device_limit" && e.devices) {
        retry = e.retry;
        choice.replaceChildren(el("p", {}, "Choose a device to remove (an old phone, a browser you no longer use):"),
          ...e.devices.map((d, n) => el("label", { class: "check" },
            el("input", Object.assign({ type: "radio", name: "remove", value: String(d.id) }, n === 0 ? { checked: "" } : {})),
            ` Device added ${new Date(d.created_at * 1000).toLocaleDateString()}, last seen ${new Date(d.last_seen_at * 1000).toLocaleDateString()}`)));
      }
      throw e;
    }
    code.input.value = "";
    await syncAccount(p).catch(() => p);
    navigator.storage && navigator.storage.persist && navigator.storage.persist().catch(() => {});
    await sayAdded(p);
    location.assign(`${base}/`);
    return "Done.";
  });
  form.insertBefore(choice, form.querySelector("button"));
  show(
    el("h1", {}, "Forgot your password"),
    ...[inAppNotice()].filter(Boolean),
    el("p", {}, "With the recovery code you were shown when your account was made (or made later in My account), set a new password here. Your notes stay; your other devices stay signed in and are told."),
    form,
    el("p", { class: "muted" }, "No code? Ask your library's admin for a new link (Reset hub password); your notes then come back from a device you are still signed in on."),
  );
}

/** `/invite#<secret>.<one-time key>`: create an account, or set a new password. */
async function invitePage() {
  const fragment = location.hash.slice(1);
  // The link is a key: out of the address bar and the history at once.
  history.replaceState(null, "", location.pathname);
  if (fragment && !(await newestApp(fragment))) {
    return;
  }
  if (!fragment) {
    show(el("h1", {}, "Open the whole invite link"), el("p", {}, "The link you got ends in a long code after #. Open it again as it came."));
    return;
  }
  show(el("h1", {}, "Opening your invite…"));
  let preview;
  try {
    preview = await account.previewInvite(fragment);
  } catch (e) {
    show(el("h1", {}, "This invite does not open"), el("p", { class: "error" }, unreachable(e) ? "The hub cannot be reached; open the link again with a connection." : e.message));
    return;
  }
  const library = preview.payload.library_name || `@${preview.handle}`;
  const min = (await account.rules()).min_chars;
  const pw = passwordField(`Password (at least ${min} characters)`, "new-password");
  const repeat = passwordField("Repeat it", "new-password");
  const check = () => {
    if ([...pw.input.value].length < min) {
      throw new account.Refused(`Use at least ${min} characters; a few words are easy to remember.`, "bad_request");
    }
    if (pw.input.value !== repeat.input.value) {
      throw new account.Refused("The two passwords differ.", "bad_request");
    }
  };
  if (preview.kind === "reset") {
    show(
      el("h1", {}, `A new password for ${fullAddress(preview.name, preview.handle)}`),
      ...[inAppNotice()].filter(Boolean),
      el("p", {}, `${library} sent you this link to set a new password. Your address and books stay; your notes and places stay on the devices you are signed in on.`),
      smallForm(null, [pw, repeat], "Set password", async () => {
        check();
        const p = await account.redeemInvite(preview, { password: pw.input.value });
        await syncAccount(p).catch(() => p);
        await sayAdded(p);
        location.assign(`${base}/`);
        return "Done.";
      }, { username: `${fullAddress(preview.name, preview.handle)}` }),
    );
    return;
  }
  const field = textField("Your address", "", { maxlength: "33", placeholder: "grandma", autocomplete: "username" });
  const address = el("p", { class: "hint" }, `Your address: ….${preview.handle}@${account.hubName()}`);
  field.input.addEventListener("input", () => {
    address.textContent = `Your address: ${field.input.value.trim().replace(/^@/, "").toLowerCase() || "…"}.${preview.handle}@${account.hubName()}`;
  });
  // The address as it will read, and its rules, right under its field.
  const name = {
    input: field.input,
    node: el("div", {}, field.node, address,
      el("p", { class: "hint" }, "You sign in with it: Latin letters, digits, dashes or underscores. Choose it for good: it cannot be changed later.")),
  };
  show(
    el("h1", {}, `Join ${library}`),
    ...[inAppNotice()].filter(Boolean),
    el("p", {}, `${library} invites you to read its books on this device and on any other you sign in on.`),
    el("ul", {},
      el("li", {}, "Every member of the library can open every book the library sends to the hub."),
      el("li", {}, "Your notes and reading places sync between your devices, sealed under a key only your devices hold. The admin can reset your password and manage your access to the books, but cannot read your notes and mail."),
      el("li", {}, "The hub stores everything encrypted and never sees your password.")),
    smallForm(null, [name, pw, repeat], "Create account", async () => {
      const normalized = await account.normalizeName(name.input.value);
      if (!normalized) {
        throw new account.Refused("Your address has 3 to 32 Latin letters, digits, dashes or underscores, like grandma or olga_s.", "bad_request");
      }
      check();
      // How they appear in the library: the admin's name for them, else their address
      // name; changed any time in My account.
      let p = await account.redeemInvite(preview, {
        name: normalized,
        password: pw.input.value,
        displayName: preview.payload.profile_name || normalized,
      });
      // The first device makes the recovery code, shown once (V3 Phase 43).
      let code = null;
      try {
        code = await account.newRecoveryCode(p, pw.input.value);
        p = (await store.account(p.account)) || p;
      } catch (e) {
        // Made later in My account.
      }
      await syncAccount(p).catch(() => p);
      await sayAdded(p);
      if (!code) {
        location.assign(`${base}/`);
        return "Done.";
      }
      const go = el("a", { class: "button primary", href: `${base}/` }, "I have kept it: to the Bookshelf");
      show(el("h1", {}, `Welcome to ${library}`),
        el("p", {}, "One more thing: your recovery code. If you forget your password, it gives you your notes back."),
        recoveryCodeBox(p, code),
        el("div", { class: "hub-device-actions" }, go));
      return "Done.";
    }),
    el("p", { class: "muted" }, "How you appear to the library (any name, a colour) can be set later in My account."),
  );
}

// ---- Reading view --------------------------------------------------------------

/** A message in place of the text. */
function readerMessage(title, ...lines) {
  const text = document.querySelector("article.reader .text");
  text.replaceChildren(el("h1", {}, title), ...lines.map((line) => el("p", {}, line)));
  text.append(el("p", {}, el("a", { href: `${base}/` }, "Bookshelf")));
}

/**
 * The hub out of reach and publication `id` not on this device: it comes by itself
 * with the books ahead, or (with them off or the books being read only) once asked
 * for with "Download when online".
 */
function notOnDevice(id) {
  readerMessage("The book could not be opened", "The hub cannot be reached, and this book is not saved on this device yet.");
  const text = document.querySelector("article.reader .text");
  const later = el("p", {}, "It downloads by itself next time this device is online.");
  const wanted = localSet(AHEAD_WANTED);
  if (aheadSetting() === "all" || wanted.has(id)) {
    text.querySelector("p").after(later);
    return;
  }
  const ask = el("button", { type: "button", class: "primary" }, "Download when online");
  const line = el("p", {}, ask);
  ask.addEventListener("click", () => {
    const set = localSet(AHEAD_WANTED);
    set.add(id);
    keepSet(AHEAD_WANTED, set);
    line.replaceWith(later);
  });
  text.querySelector("p").after(line);
}

/** Resolves with `value` after `ms`. */
function after(ms, value) {
  return new Promise((resolve) => setTimeout(() => resolve(value), ms));
}

/**
 * Whether the Service Worker controls this page (it keeps the blobs fetched): waits
 * for a worker being installed (the first visit: it fetches the app's files first);
 * false without one (none in this browser, its registration failed, or a reload that
 * bypassed it).
 */
async function controlled() {
  const registration = await registered;
  if (!registration) {
    return false;
  }
  const sw = navigator.serviceWorker;
  if (sw.controller) {
    return true;
  }
  if (!(await Promise.race([sw.ready.then(() => true, () => false), after(30000, false)]))) {
    return false;
  }
  return Boolean(sw.controller) || Promise.race([
    new Promise((resolve) => sw.addEventListener("controllerchange", () => resolve(true), { once: true })),
    after(3000, false),
  ]);
}

/** The message of a book whose copy on the hub is gone, with no copy here. */
function goneFromHub() {
  readerMessage("This book is no longer on the hub", "Its copy on the hub is gone: it was not opened for a long time, or the library deleted it. Ask the library to send it again.");
}

// The pause before the reading view looks again for a book asked for when the hub
// answered at once with nothing new (an older hub, its cap on held calls) or could not
// be reached; else it holds a pull open (`store.awaitChange`).
const REQUEST_POLL_MS = 15000;

/** Resolves once the page is visible. */
function visible() {
  return new Promise((resolve) => {
    if (!document.hidden) {
      resolve();
      return;
    }
    const shown = () => {
      if (!document.hidden) {
        document.removeEventListener("visibilitychange", shown);
        resolve();
      }
    };
    document.addEventListener("visibilitychange", shown);
  });
}

/**
 * Waits for account `p` to change on the hub while the page is visible: a held pull
 * (Phase 31.7), let go of when the page is hidden; REQUEST_POLL_MS when the hub
 * answers at once or is out of reach. Throws `store.Unpaired`.
 */
async function waitForChange(p) {
  await visible();
  while (store.replaced()) {
    // Another tab made another account active: this one is not asked about.
    await after(REQUEST_POLL_MS);
  }
  const controller = new AbortController();
  const hidden = () => {
    if (document.hidden) {
      controller.abort();
    }
  };
  document.addEventListener("visibilitychange", hidden);
  try {
    if ((await store.awaitChange(p, controller.signal)) === "quick") {
      await after(REQUEST_POLL_MS);
    }
  } catch (e) {
    if (e instanceof store.Unpaired) {
      throw e;
    }
    if (controller.signal.aborted) {
      await visible();
    } else {
      await after(REQUEST_POLL_MS);
    }
  } finally {
    document.removeEventListener("visibilitychange", hidden);
  }
}

/** How many days this hub keeps a book after it was last opened (0: always), or null. */
async function expiryDays() {
  const info = await store.api("info").then((r) => (r.ok ? r.json() : null)).catch(() => null);
  const days = info && info.limits ? info.limits.publication_expiry_days : null;
  return Number.isInteger(days) ? days : null;
}

/**
 * The reading view of shelf item `item` of account `p` whose copy on the hub is gone
 * and not kept here (Phase 31.6: the hub keeps books only for a while): asks the
 * library for it with a `book_request` (as the Showcase's Get this book; the library
 * sends a book on the member's own shelf even from a closed folder) and waits for
 * the account to change (`waitForChange`); the book opens once its shelf item names a new
 * publication. A refusal, or the book leaving the shelf, ends the wait. A book the
 * hub's operator took down (`410`) is not asked for.
 */
async function askLibrary(p, item) {
  if (item.kind === store.LENT_KIND) {
    // A shared copy is never asked for again by itself: the person decides.
    const from = item.from_name || "The library";
    readerMessage(`${item.title || "This book"} is no longer on the hub`,
      `${from} shared it for a few days, and it was not downloaded to this device in time. Ask for it again from ${from}'s catalog in Explore.`);
    return;
  }
  if (await store.takenDown(p, item.publication).catch((e) => {
    if (e instanceof store.Unpaired) {
      throw e;
    }
    return false;
  })) {
    // A legal step of the hub's operator: the library is not asked to send it again.
    sayTakenDown();
    return;
  }
  const text = document.querySelector("article.reader .text");
  const name = libraryName(p);
  const title = item.title || "Untitled";
  const id = await bookId(c.unbase64url(item.content_key));
  const days = await expiryDays();
  const why = days ? `Its copy on the hub is gone (this hub keeps a book ${days} ${days === 1 ? "day" : "days"} after it was last opened), and it is not on this device.` : "Its copy on the hub is gone, and it is not on this device.";
  let onlineAt = null;
  const contact = await libraryWindow(p);
  let offline = false;
  let asked = false;
  let seen = false;
  const draw = () => {
    const status = offline
      ? "Offline: the request goes out once this device is online."
      : seen
        ? `${name} got the request for this book: it comes when its computer is on.`
        : `Asked ${name} for this book: it comes when its computer is on.`;
    text.replaceChildren(el("div", { class: "hub-download" },
      ...[
        el("h1", {}, title),
        el("p", {}, why),
        el("p", { class: "notice hub-waiting", role: "status" }, status),
        onlineNode(el, name, onlineAt, contact),
        el("p", {}, el("a", { href: `${base}/` }, "Bookshelf")),
      ].filter(Boolean)));
  };
  // One look: false when the wait is over.
  const look = async () => {
    try {
      p = await syncAccount(p);
      offline = false;
    } catch (e) {
      if (e instanceof store.Unpaired) {
        throw e;
      }
      offline = unreachable(e);
      if (!offline) {
        console.error(e);
      }
    }
    const now = (await store.shelf(p)).find((i) => i.content_key === item.content_key);
    if (!now) {
      readerMessage("This book is no longer on your shelf", `${title} was taken off your Bookshelf.`);
      return false;
    }
    if (now.publication !== item.publication) {
      location.replace(`${base}/r/${now.publication}`);
      return false;
    }
    const request = await store.get(p, "book_request", id).catch(() => null);
    if (asked && request && request.state === "refused") {
      readerMessage(`${name} did not send this book`, request.reason === "closed"
        ? `${name} does not send ${title} any more. Ask its admin.`
        : refusalText(name, request.reason));
      return false;
    }
    if (asked && !request && !offline) {
      // Answered, yet the shelf names the same publication: it is on the hub again.
      if (await store.blob(p, item.publication, "manifest").catch(() => null)) {
        location.reload();
        return false;
      }
    }
    // A request the library has seen (V3 Phase 45) is still open: not asked again.
    if (!isOpenRequest(request)) {
      await requestBook(p, id);
      store.push(p).catch(() => {});
    }
    seen = Boolean(request) && request.state === "seen";
    asked = true;
    onlineAt = await libraryOnlineAt(p, onlineAt);
    draw();
    return true;
  };
  draw();
  while (await look()) {
    await waitForChange(p);
  }
}

/**
 * Fetches the blobs `todo` of publication `id` through the Service Worker (which keeps
 * them), four at a time. `onBlob` after each one kept; `idle`: each fetch waits for
 * the page to be idle (an open book reads on undisturbed); `maxBytes`: stops once the
 * blobs fetched pass it; `stop()`: stops when it says so. Resolves with
 * `{ failure, bytes }`: failure null, "gone" (the hub's copy went), "space" (the
 * worker could not keep a blob: the storage is full), "large" (past `maxBytes`),
 * "stopped", or the error (the hub out of reach, `store.Unpaired`).
 */
async function fetchBlobs(p, id, todo, { onBlob = () => {}, idle = false, maxBytes = Infinity, stop = () => false } = {}) {
  let failure = null;
  let bytes = 0;
  let next = 0;
  const fetchSome = async () => {
    while (!failure && next < todo.length) {
      if (idle) {
        await idleMoment();
      }
      if (stop()) {
        failure = failure || "stopped";
        return;
      }
      const path = todo[next++];
      let sealed;
      try {
        sealed = await store.blob(p, id, path);
      } catch (e) {
        failure = failure || e;
        return;
      }
      if (!sealed) {
        failure = failure || "gone";
      } else if (!(await store.cached(id, path))) {
        // The worker serves what it could not keep: the storage is full.
        failure = failure || "space";
      } else {
        bytes += sealed.length;
        if (bytes > maxBytes) {
          failure = failure || "large";
        }
        onBlob();
      }
    }
  };
  await Promise.all([fetchSome(), fetchSome(), fetchSome(), fetchSome()]);
  return { failure, bytes };
}

/** Resolves when the page is idle (soon, where the browser cannot say). */
function idleMoment() {
  return new Promise((resolve) => {
    if (typeof requestIdleCallback === "function") {
      requestIdleCallback(() => resolve(), { timeout: 2000 });
    } else {
      setTimeout(resolve, 50);
    }
  });
}

/**
 * Puts the whole of `book` (a hub publication) on this device before it opens: every
 * blob not in the cache yet, four at a time through the Service Worker, with a
 * download view in place of the text (progress, Cancel, Try again). Blobs already
 * kept stay, so an interrupted download goes on where it stopped.
 *
 * Resolves with true when the book is on this device as a whole (marked offline),
 * false when it can only open from the network (no Service Worker controls this page:
 * nothing is kept), "gone" when its copy on the hub went during the download, and null
 * when it does not open (a message is shown: not enough space). Throws
 * `store.Unpaired`.
 */
async function downloadBook(book) {
  if (book.copy) {
    return true;
  }
  if (!(await controlled())) {
    return false;
  }
  const paths = book.paths();
  const total = paths.length;
  const text = document.querySelector("article.reader .text");
  const title = book.summary.title || "Untitled";
  let first = true;
  for (;;) {
    const todo = await store.missing(book.id, paths);
    let done = total - todo.length;
    if (!todo.length) {
      await store.markOffline(book.p, book.id, book.summary.content_key);
      return true;
    }
    if (first) {
      first = false;
      // An evicted copy is a lost book until the library sends it again.
      store.navigatorPersist();
    }
    const bar = el("progress", { max: String(total), value: String(done) });
    const count = el("p", { class: "hub-download-count" }, `${done} of ${total}`);
    text.replaceChildren(
      el("div", { class: "hub-download" },
        el("h1", {}, title),
        el("p", { role: "status" }, "Downloading for offline reading"),
        bar,
        count,
        el("p", {}, el("a", { class: "button", href: `${base}/` }, "Cancel"))),
    );
    const { failure } = await fetchBlobs(book.p, book.id, todo, {
      onBlob: () => {
        done++;
        bar.value = done;
        count.textContent = `${done} of ${total}`;
      },
    });
    if (!failure) {
      continue;
    }
    if (failure instanceof store.Unpaired) {
      throw failure;
    }
    if (failure === "gone") {
      return "gone";
    }
    if (failure === "space") {
      text.replaceChildren(el("div", { class: "hub-download" },
        el("h1", {}, "Not enough space on this device for this book"),
        el("p", {}, `${title}: ${done} of ${total} downloaded. Make room on this device (My account → On this device shows how much is kept), then open the book again.`),
        el("p", {}, el("a", { class: "button", href: `${base}/device` }, "My account"), " ", el("a", { href: `${base}/` }, "Bookshelf"))));
      return null;
    }
    if (!unreachable(failure)) {
      console.error(failure);
    }
    const again = el("button", { type: "button", class: "primary" }, "Try again");
    text.replaceChildren(el("div", { class: "hub-download" },
      el("h1", {}, title),
      el("p", {}, unreachable(failure)
        ? `The download stopped at ${done} of ${total}: the hub is out of reach.`
        : `The download stopped at ${done} of ${total}: ${failure.message || failure}`),
      el("p", {}, again, " ", el("a", { class: "button", href: `${base}/` }, "Cancel"))));
    again.focus();
    await new Promise((resolve) => again.addEventListener("click", resolve, { once: true }));
  }
}

// ---- Books ahead ----
//
// The books of the shelf come to this device before they are opened (Phase 41.2):
// after a successful sync, while the app is open and visible, one book at a time,
// newest first, through `fetchBlobs` (so into the worker's cache as at an opening;
// the manifest's fetch counts as an opening on the hub). "Download books ahead" (per
// browser): all on the shelf (the default), the books being read, or off; a book
// asked for with "Download when online" goes too. Not with Data Saver on, not past
// AHEAD_MAX_USAGE of the app's storage or with less than AHEAD_MIN_FREE left, never a
// book past AHEAD_MAX_BOOK (it downloads when it is opened); in an open book each blob
// waits for an idle moment. The hub out of reach stops the queue until the next
// successful sync. Then the reading fonts not kept yet, once.

const AHEAD_SETTING = "sg-ahead";
const AHEAD_MAX_USAGE = 1e9;
const AHEAD_MAX_BOOK = 50e6;
const AHEAD_MIN_FREE = 200e6;
// Publications past AHEAD_MAX_BOOK (they download when opened), and those asked for
// with "Download when online", as JSON lists of ids in this browser.
const AHEAD_LARGE = "sg-ahead-large";
const AHEAD_WANTED = "sg-ahead-wanted";

/** AHEAD_MAX_BOOK, which a debug build's check may lower (hub_offline_smoke.mjs). */
function aheadMaxBook() {
  const test = window.sgLog ? Number(localValue("sg-ahead-max-book")) : 0;
  return test > 0 ? test : AHEAD_MAX_BOOK;
}

/** "all", "reading" or "off". */
function aheadSetting() {
  const value = localValue(AHEAD_SETTING);
  return value === "reading" || value === "off" ? value : "all";
}

function localSet(key) {
  try {
    const list = JSON.parse(localValue(key) || "[]");
    return new Set(Array.isArray(list) ? list : []);
  } catch (e) {
    return new Set();
  }
}

function keepSet(key, set) {
  keepLocal(key, JSON.stringify([...set]));
}

/** Whether the browser asks to save data (Data Saver; Chromium only). */
function savingData() {
  return Boolean(navigator.connection && navigator.connection.saveData);
}

/**
 * The queue: `state` "" (nothing to do), "downloading" (`done` of `total`), "data"
 * (Data Saver), "full" (AHEAD_MAX_USAGE), "space" (the device short of space),
 * "stopped" (the hub out of reach), "done"; `onChange` for My account.
 */
const ahead = { running: null, state: "", done: 0, total: 0, onChange: null, skip: new Set(), fontsAsked: false };

function aheadState(state) {
  ahead.state = state;
  if (ahead.onChange) {
    ahead.onChange();
  }
}

/** Starts the queue unless it runs; `idle` in an open book. */
function startAhead({ idle = false } = {}) {
  if (!ahead.running) {
    ahead.running = runAhead(idle).catch((e) => {
      if (e instanceof store.Unpaired) {
        return;
      }
      if (!unreachable(e)) {
        console.error(e);
      }
      aheadState("stopped");
    }).finally(() => {
      ahead.running = null;
    });
  }
  return ahead.running;
}

/** The shelf books of account `p` to download ahead now, newest first. */
async function aheadBooks(p) {
  const setting = aheadSetting();
  const wanted = localSet(AHEAD_WANTED);
  const large = localSet(AHEAD_LARGE);
  const list = [];
  const offline = await store.offline(p).catch(() => new Set());
  const copies = await store.copies(p).catch(() => []);
  for (const item of await store.shelf(p).catch(() => [])) {
    const id = item.publication;
    // A copy on another hub this page may not read from: the next page may.
    if (item.kind === "file" || offline.has(id) || large.has(id) || ahead.skip.has(id) || !store.mayRead(item.hub)) {
      continue;
    }
    // A book file's copy, or an earlier publication kept whole, opens instead.
    if (copies.some((x) => x.content_key === item.content_key) || await keptCopy(p, item)) {
      continue;
    }
    if (wanted.has(id) || setting === "all" || (setting === "reading" && item.position)) {
      list.push(item);
    }
  }
  list.sort((a, b) => (Number(b.updated_at) || 0) - (Number(a.updated_at) || 0));
  return list;
}

/** Why no more is downloaded ahead ("full", "space"), or null. */
async function aheadRoom() {
  const storage = await store.storageInfo();
  if (storage.usage !== null && storage.usage >= AHEAD_MAX_USAGE) {
    return "full";
  }
  if (storage.usage !== null && storage.quota !== null && storage.quota - storage.usage < AHEAD_MIN_FREE) {
    return "space";
  }
  return null;
}

let wasmReady = null;
/** The WASM module, loaded once. */
function wasmModule() {
  if (!wasmReady) {
    wasmReady = import("./pkg/shelfgauge.js").then(async (wasm) => {
      await wasm.default();
      return wasm;
    });
    wasmReady.catch(() => {
      wasmReady = null;
    });
  }
  return wasmReady;
}

/** Downloads shelf book `item` of `p` whole: null, or `fetchBlobs`'s failure. */
async function aheadOne(p, item, idle) {
  const id = item.publication;
  const sealed = await store.blob(p, id, "manifest");
  if (!sealed) {
    return "gone";
  }
  const opened = await bookKey(p, id, sealed);
  if (opened.message) {
    return "gone";
  }
  const wasm = await wasmModule();
  const book = new Book(opened.p, id, opened.key, new wasm.Reader(await c.openBlob(opened.key, c.unhex(id), "manifest", sealed)));
  if (book.summary.content_key !== item.content_key) {
    return "gone";
  }
  const todo = await store.missing(id, book.paths());
  const { failure } = await fetchBlobs(opened.p, id, todo, { idle, maxBytes: aheadMaxBook(), stop: () => document.hidden });
  if (!failure) {
    await store.markOffline(opened.p, id, book.summary.content_key);
  }
  return failure;
}

async function runAhead(idle) {
  if (!(await controlled())) {
    return;
  }
  const p = await store.current();
  for (;;) {
    if (!p || store.replaced()) {
      return; // Another tab made another account active.
    }
    if (savingData()) {
      aheadState("data");
      return;
    }
    await visible();
    const list = await aheadBooks(p);
    if (!list.length) {
      break;
    }
    const room = await aheadRoom();
    if (room) {
      aheadState(room);
      return;
    }
    ahead.total = ahead.done + list.length;
    aheadState("downloading");
    const item = list[0];
    let failure;
    try {
      failure = await aheadOne(p, item, idle);
    } catch (e) {
      if (!item.hub) {
        throw e;
      }
      failure = e;
    }
    const id = item.publication;
    if (failure === null) {
      ahead.done++;
      const wanted = localSet(AHEAD_WANTED);
      if (wanted.delete(id)) {
        keepSet(AHEAD_WANTED, wanted);
      }
    } else if (failure === "stopped") {
      // Hidden: on once it is shown.
    } else if (failure === "large") {
      const large = localSet(AHEAD_LARGE);
      large.add(id);
      keepSet(AHEAD_LARGE, large);
      await store.dropBlobs((x) => x === id);
    } else if (failure === "space") {
      aheadState("space");
      return;
    } else if (failure === "gone" || (item.hub && navigator.onLine && !(failure instanceof store.Unpaired))) {
      // Asked for again when it is opened (`askLibrary`). Whatever another hub answers
      // holds up its own books only.
      ahead.skip.add(id);
    } else if (failure instanceof store.Unpaired) {
      throw failure;
    } else {
      if (!unreachable(failure)) {
        console.error(failure);
      }
      aheadState("stopped");
      return;
    }
  }
  // The reading fonts not kept yet, once (the worker keeps them, sw.js).
  if (!ahead.fontsAsked && !(await aheadRoom()) && navigator.serviceWorker.controller) {
    ahead.fontsAsked = true;
    navigator.serviceWorker.controller.postMessage({ type: "keep-fonts" });
  }
  aheadState(ahead.done ? "done" : "");
}

/** The queue's state for My account, or "". */
function aheadLine() {
  switch (ahead.state) {
    case "downloading":
      return `Downloading ${Math.min(ahead.done + 1, ahead.total)} of ${ahead.total} books`;
    case "data":
      return "Paused: Data Saver is on";
    case "full":
      return `Stopped: books downloaded ahead may take ${formatBytes(AHEAD_MAX_USAGE)}, which is used; books still download when opened`;
    case "space":
      return "Stopped: this device is short of space";
    case "stopped":
      return "Stopped: the hub is out of reach; goes on with the next sync";
    case "done":
      return "Every book of the shelf is on this device";
    default:
      return "";
  }
}

/** The opened publication: the WASM reader plus what it needs to fetch more. */
class Book {
  constructor(p, id, key, reader, copy = null) {
    this.p = p;
    this.id = id;
    // A book file's copy on this device: blobs from IndexedDB, never from the hub.
    this.copy = copy;
    this.idBytes = c.unhex(id);
    this.key = key;
    this.reader = reader;
    this.summary = JSON.parse(reader.summary());
    this.loaded = new Map();
    this.images = new Map();
  }

  async open(path) {
    const sealed = this.copy ? await store.copyBlob(this.p, this.id, path) : await store.blob(this.p, this.id, path);
    if (!sealed) {
      throw new Error("gone");
    }
    return c.openBlob(this.key, this.idBytes, path, sealed);
  }

  /** Makes part `n` (0-based) renderable. */
  part(n) {
    if (!this.loaded.has(n)) {
      const loading = this.open(`p/${n}`).then((bytes) => this.reader.addPart(n, bytes));
      loading.catch(() => this.loaded.delete(n));
      this.loaded.set(n, loading);
    }
    return this.loaded.get(n);
  }

  /**
   * Loads every part and builds the book's text in WASM (quotes, positions, lists and
   * search need the whole book). Once per page.
   */
  text() {
    if (!this.textReady) {
      this.textReady = (async () => {
        const count = this.summary.parts.length;
        // A few at a time, the open part first (it is in already).
        for (let at = 0; at < count; at += 4) {
          const batch = [];
          for (let n = at; n < Math.min(at + 4, count); n++) {
            batch.push(this.part(n));
          }
          await Promise.all(batch);
        }
        this.reader.loadText();
      })();
      this.textReady.catch(() => {
        this.textReady = null;
      });
    }
    return this.textReady;
  }

  /** The paths of every blob of the book: the manifest, its parts and its images. */
  paths() {
    const paths = ["manifest"];
    for (let n = 0; n < this.summary.parts.length; n++) {
      paths.push(`p/${n}`);
    }
    for (let n = 0; n < this.summary.images.length; n++) {
      paths.push(`i/${n}`);
    }
    return paths;
  }

  /** A `blob:` URL of image `imageId`, or null. */
  image(imageId) {
    if (!this.images.has(imageId)) {
      const index = this.summary.images.findIndex((i) => i.id === imageId);
      this.images.set(imageId, index < 0 ? Promise.resolve(null) : this.open(`i/${index}`)
        .then((bytes) => URL.createObjectURL(new Blob([bytes], { type: this.summary.images[index].mime })))
        .catch((e) => {
          console.error(e);
          return null;
        }));
    }
    return this.images.get(imageId);
  }

  /**
   * Fills in the images of `root` (rendered with ids instead of URLs). An image the
   * publication does not carry (sent without images, `[hub] images = "none"`) shows
   * as a small placeholder with its alt text.
   */
  fillImages(root) {
    for (const img of root.querySelectorAll("img[data-image]")) {
      const imageId = img.dataset.image;
      img.removeAttribute("data-image");
      if (!this.summary.images.some((i) => i.id === imageId)) {
        const alt = (img.getAttribute("alt") || "").trim();
        img.replaceWith(el("span", { class: "image-missing" }, alt || "Image"));
        continue;
      }
      this.image(imageId).then((url) => {
        if (url) {
          img.src = url;
        }
      });
    }
  }
}

/** The part a progress share falls in (`?progress=`), as the track asks for it. */
function partAtShare(list, share) {
  let found = 0;
  list.forEach((part, i) => {
    if (part.progress && part.progress.start <= share) {
      found = i;
    }
  });
  return found;
}

function partNav(summary, index) {
  const count = summary.parts.length;
  const link = (i, rel, label) => el("a", { href: `?part=${i + 1}`, rel, title: `${summary.parts[i].title} (${rel === "prev" ? "←" : "→"})` }, label);
  return [
    index > 0 ? link(index - 1, "prev", `‹ ${summary.parts[index - 1].title}`) : el("span"),
    el("span", { class: "muted", lang: "en" }, `Part ${index + 1} of ${count}`),
    index + 1 < count ? link(index + 1, "next", `${summary.parts[index + 1].title} ›`) : el("span"),
  ];
}

/**
 * Points the sidebar's book link at the card of shelf item `item` of account `p` in
 * Explore when the catalog this device keeps of its library has the book (looked up in
 * the background); otherwise it stays on the Bookshelf.
 */
async function linkBookCard(p, item) {
  try {
    if (!item.content_key || !(await inCatalog(p, [item])).has(item.content_key)) {
      return;
    }
    document.querySelector(".toc-book-link").href = await cardUrl(item);
  } catch (e) {
    console.error(e);
  }
}

/** Fills the reading view with part `index` of `book`. */
function fillPage(book, index, html) {
  const s = book.summary;
  const part = s.parts[index];
  const root = document.documentElement;
  if (s.lang) {
    root.lang = s.lang;
  }
  if (root.lang !== "en") {
    document.querySelector(".topbar").lang = "en";
  }
  const partTitle = part ? part.title : "";
  const authors = s.authors.join(", ");
  document.title = `${s.parts.length > 1 ? `${s.title} — ${partTitle}` : s.title} · shelfgauge`;
  const article = document.querySelector("article.reader");
  const head = article.querySelector(".reader-head");
  head.querySelector(".book-link").textContent = s.title;
  head.querySelector(".part-title").textContent = partTitle ? ` · ${partTitle}` : "";
  document.querySelector(".toc-book .book-title").textContent = s.title;
  const tocAuthors = document.querySelector(".toc-book .book-authors");
  tocAuthors.textContent = authors;
  tocAuthors.hidden = !authors;
  document.querySelector(".toc-book-link").title = authors ? `${s.title} — ${authors}` : s.title;
  for (const nav of article.querySelectorAll(".reader-nav")) {
    nav.replaceChildren(...partNav(s, index));
  }
  const text = article.querySelector(".text");
  // Escaped HTML from the instance's renderer (WASM), never markup from the hub.
  text.innerHTML = html;
  book.fillImages(text);

  const toc = book.reader.renderToc(index);
  const tocTab = document.querySelector('.reader-tabs a[data-tab="toc"]');
  const tocPanel = document.getElementById("tab-toc");
  if (toc && tocTab && tocPanel) {
    tocPanel.innerHTML = toc;
    tocTab.hidden = false;
  } else if (!toc) {
    tocTab?.remove();
    tocPanel?.remove();
  }

  document.querySelector(".running-title").textContent =
    (part && part.head) || `${authors ? `${authors} · ` : ""}${s.title}`;
  const progress = part && part.progress;
  if (progress) {
    article.dataset.progressStart = progress.start;
    article.dataset.progressEnd = progress.end;
  }
  document.querySelector(".status-progress").textContent =
    progress ? `${Math.floor((progress.start * 100) / SHARE_SCALE)} %` : "100 %";
  const track = document.querySelector(".status-line .track");
  track.dataset.href = location.pathname;
  track.replaceChildren(...s.chapters.map((chapter) => el("i", { class: "tick chapter", "data-at": chapter.at, "data-title": chapter.title })));
}

/** Unix seconds, as the instance's records use. */
function now() {
  return Math.floor(Date.now() / 1000);
}

/**
 * The `updated_at` of a change to `record`: now, but always after its previous version,
 * so a change made in the second the record was made or synced still wins the merge
 * (the newest `updated_at` wins; a tie goes by the record's bytes). As the instance's
 * `store::set_note` and `store::delete` do.
 */
function changedAt(record) {
  return Math.max(now(), (Number(record.updated_at) || 0) + 1);
}

/** Code points (the limits count them, as the instance does). */
function cpLength(text) {
  let n = 0;
  for (const _ of text) {
    n += 1;
  }
  return n;
}

/** The ordinal of a block id ("b12" → 12). */
function ordinal(block) {
  return Number(block.slice(1));
}

/**
 * Sync of this page: pushes changes made here (soon after a change; a position 10 s
 * after the last one, and at once when the page is hidden), pulls on opening, when the device comes
 * online and every few minutes while the page is visible; `onChange` runs when the
 * pull changed records.
 */
class Sync {
  constructor(p, onChange) {
    this.p = p;
    this.onChange = onChange;
    this.timer = null;
    this.running = null;
    // After a pull that reached the hub.
    this.onSynced = null;
    // Whether the last push failed (the status line's mark, `unsent`).
    this.unpushed = false;
    addEventListener("online", () => this.now());
    setInterval(() => {
      if (document.visibilityState === "visible") {
        this.now();
      }
    }, 5 * 60 * 1000);
    // Changes waiting for their push (a mark made just before) go out now: a hidden
    // page may be frozen before a timer fires.
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") {
        this.push({ keepalive: true });
      }
    });
  }

  /** A push in `delay` ms (a later call moves it). */
  later(delay) {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.push(), delay);
  }

  async push(options) {
    clearTimeout(this.timer);
    try {
      const { changed, refused } = await store.push(this.p, options);
      this.pushed(!refused);
      if (changed > 0) {
        this.onChange();
      }
    } catch (e) {
      this.pushed(false);
      this.failed(e);
    }
  }

  /**
   * The status line's mark (`.status-unsent`): shown while records wait here after a
   * push failed, not in the moments before a push.
   */
  async pushed(ok) {
    this.unpushed = !ok;
    const mark = document.querySelector(".status-unsent");
    if (mark) {
      mark.hidden = ok || !(await store.waiting(this.p).catch(() => 0));
    }
  }

  /** Push, then pull; one at a time. */
  now() {
    if (!this.running) {
      this.running = (async () => {
        try {
          if (store.replaced()) {
            // Another tab made another account active: this one only sends.
            if (await store.waiting(this.p)) {
              await this.push();
            }
            return;
          }
          let changed = 0;
          try {
            const sent = await store.push(this.p);
            changed = sent.changed;
            this.pushed(!sent.refused);
          } catch (e) {
            this.pushed(false);
            throw e;
          }
          if (changed + (await store.pull(this.p)) > 0) {
            this.onChange();
          }
          if (this.onSynced) {
            this.onSynced();
          }
        } catch (e) {
          this.failed(e);
        } finally {
          this.running = null;
        }
      })();
    }
    return this.running;
  }

  failed(e) {
    if (e instanceof store.Unpaired) {
      dropAccount(this.p);
    } else if (!unreachable(e) && !(e instanceof store.HubFull)) {
      console.error(e);
    }
  }
}

/** Why a note on a place cannot be left without its note (the instance's words). */
const BLANK_PLACE_NOTE = "a note cannot be empty; delete it instead";

/**
 * The reader's data on this device (reader.js's `window.shelfgaugeSource`): pages of
 * other parts, lists, search results and new annotations come from the WASM module
 * and the records in IndexedDB.
 */
function deviceSource(book, item, p, sync) {
  const contentKey = book.summary.content_key;
  const article = document.querySelector("article.reader");
  const maxText = Number(article.dataset.maxText) || Infinity;
  const maxNote = Number(article.dataset.maxNote) || Infinity;
  const annotations = async () => (await store.records(p, "annotation"))
    .map((r) => r.value)
    .filter((a) => a.id && a.content_key === contentKey && a.deleted_at === null);
  const snapshot = { book_title: item.title || "", book_authors: item.authors || "" };
  return {
    async page(url) {
      const part = Number(new URL(url, location.href).searchParams.get("part")) || 1;
      const n = Math.min(Math.max(part, 1), book.summary.parts.length) - 1;
      await book.part(n);
      const doc = document.implementation.createHTMLDocument("");
      const text = doc.createElement("div");
      text.className = "text";
      text.innerHTML = book.reader.renderPart(n);
      doc.body.append(text);
      return doc;
    },
    async lists() {
      await book.text();
      return book.reader.lists(JSON.stringify(await annotations()));
    },
    async create(body) {
      await book.text();
      let anchor;
      let quoted;
      if (body.block) {
        // The top line of the screen in the block (reader.js), at most its end.
        const shown = document.getElementById(body.block);
        const offset = Number.isInteger(body.offset) && body.offset > 0
          ? Math.min(body.offset, shown ? cpLength(shown.textContent) : 0)
          : 0;
        quoted = JSON.parse(book.reader.bookmark(body.block, offset));
        anchor = { start_block: ordinal(body.block), start_offset: offset, end_block: ordinal(body.block), end_offset: offset };
      } else {
        quoted = JSON.parse(book.reader.quote(JSON.stringify({
          start_block: body.start_block,
          start_offset: body.start_offset,
          end_block: body.end_block,
          end_offset: body.end_offset,
        })));
        const length = cpLength(quoted.text);
        if (length > maxText) {
          throw new Error(`the selection is ${length} characters long; the limit is ${maxText}`);
        }
        anchor = {
          start_block: ordinal(body.start_block),
          start_offset: body.start_offset,
          end_block: ordinal(body.end_block),
          end_offset: body.end_offset,
        };
      }
      const note = typeof body.note === "string" && body.note.trim() ? body.note : null;
      if (note && cpLength(note) > maxNote) {
        throw new Error(`the note is too long; the limit is ${maxNote} characters`);
      }
      // A note on a place (no quote) needs its note. The key goes into the record only
      // when set, as the instance writes it.
      const placeNote = body.place_note === true && Boolean(body.block);
      if (body.place_note === true && (!placeNote || !note)) {
        throw new Error(BLANK_PLACE_NOTE);
      }
      const t = now();
      const id = crypto.randomUUID();
      await store.write(p, "annotation", id, Object.assign({
        id,
        content_key: contentKey,
        text: quoted.text,
        prefix: quoted.prefix,
        suffix: quoted.suffix,
        section_title: quoted.section_title,
        note,
        created_at: t,
        updated_at: t,
        deleted_at: null,
      }, placeNote ? { place_note: true } : {}, anchor, snapshot));
      sync.later(1000);
      return { id };
    },
    async remove(form) {
      const id = new URL(form.action, location.href).searchParams.get("delete");
      const record = id && await store.get(p, "annotation", id);
      if (!record || record.content_key !== contentKey) {
        throw new Error("not found");
      }
      const t = now();
      record.deleted_at = t;
      record.updated_at = changedAt(record);
      await store.write(p, "annotation", id, record);
      sync.later(1000);
    },
    // Replaces the note of a quote, bookmark or note on a place (a list's note form,
    // `?note=<id>`); blank removes it. Without quoted text, a note makes the record a
    // note on its place and a blank one a bookmark again (the instance's
    // `store::set_note`; the key is written only when set, as the instance does).
    async setNote(form, text) {
      const id = new URL(form.action, location.href).searchParams.get("note");
      const record = id && await store.get(p, "annotation", id);
      if (!record || record.content_key !== contentKey || record.deleted_at) {
        throw new Error("not found");
      }
      const note = typeof text === "string" && text.trim() ? text : null;
      if (note && cpLength(note) > maxNote) {
        throw new Error(`the note is too long; the limit is ${maxNote} characters`);
      }
      if (!record.text && note) {
        record.place_note = true;
      } else {
        delete record.place_note;
      }
      record.note = note;
      record.updated_at = changedAt(record);
      await store.write(p, "annotation", id, record);
      sync.later(1000);
    },
    async savePosition(body, keepalive) {
      await book.text();
      // Opened from the shelf: after the pull for a newer place from another device.
      const o = opening;
      if (o && o.pulled) {
        await Promise.race([o.pulled, after(OPENING_PULL_WAIT_MS)]);
      }
      if (o && o.skip) {
        return;
      }
      const position = JSON.parse(book.reader.position(body.block));
      if (!position) {
        return; // In the notes: not a reading position.
      }
      const id = c.contentId(c.unbase64url(contentKey));
      // Reading a book marked finished keeps the mark (also one of before 0.23). The
      // time is always after the stored position's: a place read here wins over every
      // position this device has seen, even one from a device whose clock runs ahead.
      const stored = await store.get(p, "position", id);
      await store.write(p, "position", id, Object.assign({
        content_key: contentKey,
        block: ordinal(body.block),
        offset: Number.isInteger(body.offset) && body.offset > 0 ? body.offset : 0,
        suffix: position.suffix,
        progress: position.progress,
        updated_at: stored ? changedAt(stored) : now(),
        finished_at: finishedAt(stored),
      }, snapshot));
      if (keepalive) {
        // Saved as the page is hidden or left (reader.js): pushed at once, as the
        // reader may go on reading on another device. Not awaited: leaving through a
        // link waits for the record on the device only (the request outlives the page).
        sync.push({ keepalive: true });
      }
      // While reading, the place stays on this device (Phase A, decision 12): it goes
      // when reading stops (hidden, left, `leaving`), or with the 5-minute round.
    },
    // Leaving with the place saved before (reader.js): what waits goes now.
    leaving() {
      sync.push({ keepalive: true });
    },
    async find(raw) {
      await book.text();
      return book.reader.find(raw);
    },
  };
}

/** Shows the results of `?find=` before reader.js starts (as the instance's page does). */
async function showFind(book, raw, hit) {
  await book.text();
  const panel = document.getElementById("tab-find");
  const template = document.createElement("template");
  // Escaped HTML from the instance's template (WASM).
  template.innerHTML = book.reader.find(raw, Number.isInteger(hit) && hit > 0 ? hit : undefined).trim();
  const results = template.content.firstElementChild;
  panel.querySelector(".find-results").replaceWith(results);
  panel.hidden = false;
  const tab = document.querySelector('.reader-tabs a[data-tab="find"]');
  tab.hidden = false;
  tab.querySelector(".tab-count").textContent = results.dataset.tabCount || "";
  tab.title = results.dataset.tabTitle || "Search results";
  tab.setAttribute("aria-label", tab.title);
  document.querySelector(".find-input").value = raw;
}

/**
 * Once per page: the reader's data (`window.shelfgaugeSource`), the sync and the
 * images of nodes added later; reader.js is loaded by the first `renderPart`.
 */
function prepareReader(book, item, p) {
  const sync = new Sync(p, () => document.dispatchEvent(new Event("shelfgauge:lists")));
  // Books ahead while reading, in the reader's idle moments.
  sync.onSynced = () => {
    startAhead({ idle: true });
    sendOthers(p).catch((e) => console.error(e));
  };
  window.shelfgaugeSource = deviceSource(book, item, p, sync);
  // Unread letters in the status line, from what is kept here; again on coming back
  // to the page, when they may have been read.
  const letters = () => mail.refreshTab().catch(() => {});
  letters();
  addEventListener("pageshow", (event) => event.persisted && letters());
  document.addEventListener("visibilitychange", () => document.visibilityState === "visible" && letters());
  // The way between parts (assets/parts.js): reader.js waits for its start there,
  // once per part shown in this page.
  parts = window.shelfgaugeParts.init({
    samePart: () => partOfAddress(view.book) === view.index && !new URLSearchParams(location.search).has("progress"),
    render: (options) => renderPart(view, options),
    reset: () => {
      if (view && view.closeNotice) {
        view.closeNotice();
        view.closeNotice = null;
      }
    },
  });
  // Images in note panels and anything else added later.
  new MutationObserver((changes) => {
    for (const change of changes) {
      for (const node of change.addedNodes) {
        if (node.nodeType === Node.ELEMENT_NODE) {
          book.fillImages(node.matches("img[data-image]") ? node.parentNode : node);
        }
      }
    }
  }).observe(document.body, { childList: true, subtree: true });
  view.started = new Promise((resolve, reject) => {
    const script = document.createElement("script");
    script.src = `${base}/assets/reader.js`;
    script.addEventListener("load", () => {
      // The lists need the whole book: they appear once it is in.
      book.text().then(() => document.dispatchEvent(new Event("shelfgauge:lists")), (e) => console.error(e));
      sync.now();
      resolve();
    });
    script.addEventListener("error", reject);
    view.loadScript = () => document.head.append(script);
  });
}

/** The publications the hub's operator took down, as heard while this page is open. */
const takenDown = new Set();

function sayTakenDown() {
  readerMessage("This book is no longer on the hub", "The hub's operator took it down.");
}

/**
 * The hub's answer for the manifest, asked in the background (sw.js): a takedown closes
 * the book (its copies here are gone). Heard from the page's start: the answer may come
 * before the book is open, which then looks in `takenDown`.
 */
function onTakenDown(publication) {
  takenDown.add(publication);
  if (view && publication === view.book.id) {
    parts.close();
    view = null;
    sayTakenDown();
  }
}
navigator.serviceWorker?.addEventListener("message", (event) => {
  if (event.data && event.data.type === "taken-down") {
    onTakenDown(event.data.publication);
  }
});
store.takedowns.addEventListener("taken-down", (event) => onTakenDown(event.detail));

// ---- Parts in the page ----
//
// The book open in this page shows its other parts here, without a new page load
// (assets/parts.js, shared with the library's reader): the book, its parts and text
// in WASM, the sync and the sidebar's lists stay; `renderPart` is this side's
// provider.

/** The book open in this page: `{ book, item, p, index }`, or null. */
let view = null;
/** The way between its parts (`window.shelfgaugeParts.init`), once a book is open. */
let parts = null;
/**
 * A book opened from the shelf at this device's position, until the pull for a newer
 * one from another device is in: `{ base, touched, skip, pulled }` (`base` the position
 * record it opened at; `touched` once the reader turns, scrolls or taps; `skip` while
 * the page goes to that newer place itself, so the place left is not saved over it;
 * `pulled` the pull), or null.
 */
let opening = null;
// A position saved meanwhile waits for the opening's pull at most this long (else
// the place the book opened at, saved after the dwell, would be newer than the
// place read on another device and win over it).
const OPENING_PULL_WAIT_MS = 10000;

/** The address of position record `position` (`?part=&o=#b`), or null outside the parts. */
function positionAddress(reader, position) {
  const part = position && Number.isInteger(position.block) ? reader.partOf(`b${position.block}`) : undefined;
  if (part === undefined) {
    return null;
  }
  // The line in the block (reader.js scrolls to it and drops `o`).
  const offset = Number.isInteger(position.offset) && position.offset > 0 ? position.offset : 0;
  return `?part=${part + 1}${offset ? `&o=${offset}` : ""}#b${position.block}`;
}

/**
 * The opening's pull in the background: a newer position from another device moves
 * the page there while the reader has not turned, scrolled or tapped yet; after that
 * it offers to (`continueNotice`).
 */
function watchOpening(v) {
  const o = opening;
  const touch = () => {
    o.touched = true;
  };
  for (const type of ["pointerdown", "keydown", "wheel", "touchstart"]) {
    addEventListener(type, touch, { capture: true, passive: true, once: true });
  }
  o.pulled.then(async () => {
    const now = await store.get(v.p, "position", c.contentId(c.unbase64url(v.item.content_key)));
    const newer = now && Number.isInteger(now.block) && (!o.base || (Number(now.updated_at) || 0) > (Number(o.base.updated_at) || 0)) && (!o.base || now.block !== o.base.block || now.offset !== o.base.offset);
    const address = newer ? positionAddress(v.book.reader, now) : null;
    if (!address) {
      opening = null;
      return;
    }
    if (!o.touched) {
      // The place left is not saved over the newer one.
      o.skip = true;
      await parts.navigate(address, { replace: true });
      opening = null;
      return;
    }
    opening = null;
    continueNotice(v, now, address);
  }).catch((e) => {
    console.error(e);
    opening = null;
  });
}

/**
 * The offer to go on where the book was read on another device: a button and a
 * dismiss; gone at the next part shown, or once the reader has read a screen on.
 */
function continueNotice(v, position, address) {
  const count = v.book.summary.parts.length;
  const part = v.book.reader.partOf(`b${position.block}`);
  // Permille, as the shelf shows it.
  const share = Number.isFinite(position.progress) ? `, ${Math.min(Math.floor(position.progress / 10), 100)} %` : "";
  const box = el("div", { class: "hub-continue", role: "status", lang: "en" });
  const close = () => {
    box.remove();
    removeEventListener("scroll", onScroll);
  };
  const startY = window.scrollY;
  const onScroll = () => {
    if (Math.abs(window.scrollY - startY) > window.innerHeight) {
      close();
    }
  };
  const go = el("button", { type: "button" }, "Continue");
  go.addEventListener("click", () => {
    close();
    parts.navigate(address);
  });
  const dismiss = el("button", { type: "button", class: "hub-continue-close", title: "Dismiss", "aria-label": "Dismiss" }, "✕");
  dismiss.addEventListener("click", close);
  box.append(el("span", {}, `Continue where you read on another device (part ${part + 1} of ${count}${share})`), go, dismiss);
  document.body.append(box);
  addEventListener("scroll", onScroll, { passive: true });
  v.closeNotice = close;
}
/** The 0-based part the address shows. */
function partOfAddress(book) {
  const params = new URLSearchParams(location.search);
  const count = book.summary.parts.length;
  const share = params.has("progress") ? Number(params.get("progress")) : NaN;
  if (Number.isFinite(share) && share >= 0 && share <= SHARE_SCALE) {
    return partAtShare(book.summary.parts, share);
  }
  return Math.min(Math.max(Number(params.get("part")) || 1, 1), Math.max(count, 1)) - 1;
}

/**
 * The provider's `render` (assets/parts.js): fills the reading view with the part of
 * the address (`?part=`, `?progress=`, `?find=`, `#block`); `stop` stops the reader
 * right before (parts.js starts it again and scrolls).
 */
async function renderPart(v, { stop }) {
  const book = v.book;
  const params = new URLSearchParams(location.search);
  const count = book.summary.parts.length;
  const share = params.has("progress") ? Number(params.get("progress")) : NaN;
  const index = partOfAddress(book);
  // reader.js loads (once) while the part is made.
  if (v.loadScript) {
    const load = v.loadScript;
    v.loadScript = null;
    load();
  }
  let html = "<p class=\"empty\">This book has no text.</p>";
  if (count) {
    await book.part(index);
    html = book.reader.renderPart(index);
  }
  // Everything that waits comes before the part is shown, so that no tap or key falls
  // between it and reader.js's start: the saved place (which reader.js does not save
  // again: just opening the book here must not overwrite a newer position from
  // another device), the search results of the address, reader.js loaded.
  const saved = await store.get(v.p, "position", c.contentId(c.unbase64url(book.summary.content_key)));
  // Whose place this history entry names (`dropOthersPlace`).
  history.replaceState(Object.assign({}, history.state, { sgAccount: v.p.account }), "");
  const raw = params.get("find");
  if (raw && raw.trim() && count) {
    await showFind(book, raw, Number(params.get("hit")));
  }
  await v.started;
  // A swap that came after this one stopped the reader again: it is shown, not this.
  stop();
  fillPage(book, index, html);
  v.index = index;
  document.querySelector(".find-form").dataset.part = index + 1;
  if (Number.isFinite(share) && share >= 0 && share <= SHARE_SCALE && count) {
    // The track's jump into another part: the block at that share, as a fragment.
    const block = window.shelfgaugeParts.blockAtShare(document.querySelector("article.reader .text"), book.summary.parts[index].progress || { start: 0, end: 0 }, share);
    history.replaceState(history.state, "", `?part=${index + 1}${block ? `#${block.id}` : ""}`);
  }
  if (saved && Number.isInteger(saved.block)) {
    document.querySelector("article.reader").dataset.savedPosition = `b${saved.block}:${Number.isInteger(saved.offset) ? saved.offset : 0}`;
  }
}

/** What account `p` has here of publication `id` (`{ copy }`, `{ kept }` or `{}`), or null. */
async function bookHere(p, id) {
  const copy = await store.copy(p, id).catch(() => null);
  if (copy) {
    return { copy };
  }
  if ((await store.shelf(p).catch(() => [])).some((i) => i.publication === id)) {
    return {};
  }
  // An earlier publication of a shelf book, kept whole here (`keptCopy`).
  const key = (await store.offlineMarks(p).catch(() => new Map())).get(id);
  return key ? { kept: key } : null;
}

/** Whether the manifest `sealed` may be account `p`'s: of its library, or not told. */
function mayOpen(p, sealed) {
  try {
    const header = c.keyHeader(sealed);
    return header.key_scope !== c.LIBRARY_SCOPE || header.library === p.library;
  } catch (e) {
    return true; // `bookKey` says what is wrong with it.
  }
}

/**
 * Where publication `id` opens (V3 Phase 53.3): the active account's `{ p, copy,
 * sealed, kept }`; `{ elsewhere }` when only another account here has the book (it
 * never opens as that one by itself); null when no account here is known to have it.
 * The hub is asked as the active account only.
 */
async function findAccount(id) {
  const p = await store.current();
  if (!p) {
    return null;
  }
  const here = await bookHere(p, id);
  if (here && here.copy) {
    return { p, copy: here.copy, sealed: await store.copyBlob(p, id, "manifest") };
  }
  if (here) {
    const shared = (await store.shelf(p).catch(() => [])).find((i) => i.publication === id && i.hub);
    if (shared && !(await store.offline(p)).has(id)) {
      // Read from another hub: this page may have been opened before it could.
      await store.ensureReads(p, shared.hub);
    }
    // A book on the device: the Service Worker serves its kept manifest at once.
    return { p, copy: null, sealed: await store.blob(p, id, "manifest"), kept: here.kept };
  }
  // A link of a book not on the shelf yet: the hub answers only the library's members
  // (the worker answers with a manifest another account keeps here).
  let failure = null;
  try {
    const sealed = await store.blob(p, id, "manifest");
    if (sealed && mayOpen(p, sealed)) {
      return { p, copy: null, sealed };
    }
  } catch (e) {
    if (e instanceof store.Unpaired) {
      throw e;
    }
    failure = e;
  }
  for (const other of await otherAccounts(p)) {
    if (await bookHere(other, id)) {
      return { elsewhere: other };
    }
  }
  if (failure) {
    throw failure;
  }
  return null;
}

/**
 * Under the message of a book the active account cannot open: a button for each other
 * account here of another library, to try as that one. The hub is not asked as them
 * before the person does.
 */
async function offerOthers() {
  const p = await store.current();
  const others = (await otherAccounts(p)).filter((a) => a.library !== p.library);
  const text = document.querySelector("article.reader .text");
  text.lastElementChild.before(...others.map((a) => el("p", {}, switchButton(a, `Try as ${accountName(a)}`))));
}

// ---- The avatar's menu: several accounts, one active (V3 Phase 53.3) ----

/** The profile colors of style.css (`.avatar.pc-0` …). */
const AVATAR_COLORS = 8;

/**
 * Up to two initials of `name`: the first letter or digit of its first two words,
 * uppercased, "?" without any (`profiles::initials` of the library).
 */
function initials(name) {
  const letters = String(name || "")
    .split(/\s+/)
    .map((word) => (word.match(/[\p{L}\p{N}]/u) || [""])[0])
    .filter(Boolean)
    .slice(0, 2)
    .join("")
    .toUpperCase();
  return letters || "?";
}

/** A color of the palette for account id `account`: the same on every device. */
function avatarColor(account) {
  let hash = 0x811c9dc5;
  for (const ch of String(account)) {
    hash = Math.imul(hash ^ ch.codePointAt(0), 0x01000193) >>> 0;
  }
  return hash % AVATAR_COLORS;
}

/** The avatar of account `p`: its initials on its color. */
function avatarNode(p) {
  return el("span", { class: `avatar pc-${avatarColor(p.account)}`, "aria-hidden": "true" }, initials(p.name));
}

/** The accounts here other than `p`, the last used first. */
async function otherAccounts(p) {
  return (await store.accounts())
    .filter((a) => !p || a.account !== p.account)
    .sort((a, b) => store.usedAt(b) - store.usedAt(a));
}

/** What `GET /api/info` said to this page (`checkProtocol`), or null. */
let hubInfo = null;

/** The dot at an account with unread letters. */
function unreadDot(text) {
  return el("span", { class: "menu-unread", role: "img", "aria-label": text, title: text });
}

/**
 * The avatar in the top bar (the shell is the same for everyone, with a person icon;
 * the reading view has none):
 * a link to My account, with a dot while another account here has unread letters. On My
 * account itself it opens the menu: the other accounts to switch to, Add account, Sign
 * out, Sign out of all accounts.
 */
async function showAccountMenu() {
  const link = document.querySelector(".account-link");
  const menu = document.querySelector(".account-menu");
  const p = await store.current();
  if (!menu || !p) {
    return;
  }
  const others = await otherAccounts(p);
  const face = [avatarNode(p)];
  for (const a of others) {
    if (await mail.unread(a).catch(() => 0)) {
      face.push(unreadDot("Unread letters in another account"));
      break;
    }
  }
  const name = (node, text) => {
    node.title = text;
    node.setAttribute("aria-label", face.length > 1 ? `${text}, unread letters in another account` : text);
    node.replaceChildren(...face);
  };
  if (route !== "/device") {
    name(link, `My account: ${accountName(p)}`);
    return;
  }
  link?.remove();
  menu.hidden = false;
  name(menu.querySelector("summary"), `Accounts: ${accountName(p)}`);
  const rows = new Map();
  for (const a of others) {
    const row = el("button", { type: "button", class: "menu-account", title: `Switch to ${accountName(a)}` }, avatarNode(a),
      el("span", { class: "menu-lines" },
        el("span", { class: "menu-address" }, shortAddress(a)),
        ...(a.library_name ? [el("span", { class: "menu-library" }, a.library_name)] : [])));
    row.addEventListener("click", () => switchTo(a.account).catch((e) => console.error(e)));
    rows.set(a, row);
  }
  const leave = el("button", { type: "button" }, "Sign out");
  leave.addEventListener("click", () => signOut(p).catch((e) => console.error(e)));
  const leaveAll = el("button", { type: "button" }, "Sign out of all accounts");
  leaveAll.addEventListener("click", askSignOutAll);
  menu.querySelector(".menu").replaceChildren(
    ...(rows.size ? [el("div", { class: "menu-accounts", role: "group", "aria-label": "Other accounts" }, ...rows.values())] : []),
    el("a", { href: `${base}/signin` }, "Add account"),
    leave,
    ...(rows.size ? [leaveAll] : []));
  menu.ontoggle = () => {
    if (menu.open) {
      markRows(rows).catch((e) => console.error(e));
    }
  };
}

/**
 * When the menu opens: a dot at an account with unread letters among those already on
 * this device (the hub is not asked), and a line at one not used here for longer than
 * half the days after which this hub deletes an unused account.
 */
async function markRows(rows) {
  const expiry = hubInfo && hubInfo.limits && Number(hubInfo.limits.expiry_days);
  for (const [a, row] of rows) {
    row.querySelectorAll(".menu-unread, .menu-expiry").forEach((node) => node.remove());
    if (await mail.unread(a).catch(() => 0)) {
      row.append(unreadDot("Unread letters"));
    }
    const days = Math.floor((Date.now() - store.usedAt(a)) / 86400000);
    if (expiry > 0 && a.role !== "owner" && days > expiry / 2) {
      row.querySelector(".menu-lines").append(el("span", { class: "menu-expiry" },
        `Not used here for ${days} days; this hub deletes accounts unused for ${expiry}.`));
    }
  }
}

// How long a switch waits for what this account has not sent yet; the rest goes later
// (`sendOthers`).
const SWITCH_SEND_MS = 2000;

/**
 * Makes account `id` active: sends what waits of the account left first. The account, or null (not switched).
 */
async function makeActive(id) {
  const next = await store.account(id);
  if (!next) {
    await showAccountMenu(); // Signed out in another tab meanwhile.
    return null;
  }
  const p = await store.current();
  if (p && navigator.onLine && await store.waiting(p).catch(() => 0)) {
    await Promise.race([store.push(p).catch(() => {}), after(SWITCH_SEND_MS)]);
  }
  await store.setCurrent(id);
  return next;
}

/**
 * Switches to account `id` and opens its Bookshelf, or with `stay` this very address
 * again.
 */
async function switchTo(id, { stay = false } = {}) {
  const next = await makeActive(id);
  if (!next) {
    return;
  }
  setFlash(`Now as ${shortAddress(next)}`);
  if (stay) {
    location.reload();
    return;
  }
  location.assign(`${base}/`);
}

/** A button that switches to account `a` and opens this page's address again. */
function switchButton(a, text) {
  const button = el("button", { type: "button", class: "primary" }, text);
  button.addEventListener("click", async () => {
    button.disabled = true;
    await switchTo(a.account, { stay: true }).catch((e) => console.error(e));
    button.disabled = false;
  });
  return button;
}

// Set for the next `/device`: sign out of all, asked and answered.
const SIGN_OUT_ALL = "shelfgauge-sign-out-all";

/**
 * Sign out of all accounts: asks, then does it on a fresh `/device`, where nothing
 * syncs or downloads into an account just forgotten.
 */
function askSignOutAll() {
  if (!confirm("Sign this device out of every account? Their books and marks are removed from this device; the accounts stay. Marks made here are sent first.")) {
    return;
  }
  sessionStorage.setItem(SIGN_OUT_ALL, "1");
  history.replaceState(null, "", location.pathname);
  location.reload();
}

/** Whether `askSignOutAll` led to this page (once). */
function takeSignOutAll() {
  try {
    const asked = sessionStorage.getItem(SIGN_OUT_ALL) === "1";
    sessionStorage.removeItem(SIGN_OUT_ALL);
    return asked;
  } catch (e) {
    return false;
  }
}

/**
 * Signs every account out as one is; those whose marks could not be sent are named and
 * asked about once more, and stay if the person says no.
 */
async function signOutAll() {
  const unsent = [];
  for (const a of await store.accounts()) {
    try {
      await store.forgetDevice(a);
    } catch (e) {
      const n = await store.waiting(a).catch(() => 0);
      if (n) {
        unsent.push([a, n]);
      } else {
        await store.forgetDevice(a, { offline: true });
      }
    }
  }
  if (unsent.length) {
    const list = unsent.map(([a, n]) => `${accountName(a)}: ${n} ${n === 1 ? "change" : "changes"}`).join("\n");
    if (confirm(`Not everything made here could be sent:\n${list}\nSign out anyway and lose it?`)) {
      for (const [a] of unsent) {
        await store.forgetDevice(a, { offline: true });
      }
    } else {
      setFlash(`Still signed in, with marks to send: ${unsent.map(([a]) => shortAddress(a)).join(", ")}.${await nowAs()}`);
    }
  }
  location.assign(`${base}/`);
}

/**
 * Another tab switched accounts: this page goes on as the account it was opened with
 * (what was begun here is saved there) and says so; a page the browser kept and shows
 * again (Back) loads anew.
 */
function accountChanged(now, replaced, restored) {
  document.querySelector(".hub-other-account")?.remove();
  if (replaced && restored) {
    location.reload();
    return;
  }
  if (replaced) {
    const reload = el("button", { type: "button" }, "Reload");
    reload.addEventListener("click", () => location.reload());
    floatingNotice(now ? `Now as ${shortAddress(now)}` : "Signed out on this device", { action: reload, cls: "hub-other-account" });
  }
  showAccountMenu().catch((e) => console.error(e));
}

/** The book key of a manifest of account `p` from its header, syncing once for a newer key. */
async function bookKey(p, id, sealed) {
  let header;
  try {
    header = c.keyHeader(sealed);
  } catch (e) {
    if (/older shelfgauge/.test(e.message)) {
      return { message: ["This book was made by an older shelfgauge", "Ask your library to send it again."] };
    }
    throw e;
  }
  if (header.key_scope === c.AUDIENCE_SCOPE) {
    // A copy another library shares (V3 Phase 52): its book key came in the
    // library's message and is kept in the shelf item.
    const item = (await store.shelf(p)).find((i) => i.publication === id && i.kind === store.LENT_KIND);
    if (!item || typeof item.book_key !== "string") {
      return { message: ["This book does not open here", "It is a copy another library shares with someone else."] };
    }
    return { p, key: await c.aesKey(c.unbase64url(item.book_key)) };
  }
  if (header.key_scope !== c.LIBRARY_SCOPE) {
    return { message: ["This book needs a newer shelfgauge", "Your hub's reader app is older than the library that sent this book."] };
  }
  let key = store.libraryKey(p, header.key_id);
  if (!key) {
    try {
      p = await syncAccount(p);
    } catch (e) {
      if (e instanceof store.Unpaired) {
        throw e;
      }
    }
    key = store.libraryKey(p, header.key_id);
  }
  if (!key) {
    return { message: ["This book needs a newer library key", "Connect to the internet to update, then open it again."] };
  }
  return { p, key: await c.bookKeyFromHeader(header, key, id) };
}

/**
 * An address this tab showed as another account (Reload or Back after a switch, a page
 * the phone dropped) names that account's place: only the book stays of it, so that
 * the place never becomes the active account's. `renderPart` marks each history entry.
 */
async function dropOthersPlace() {
  const shownAs = history.state && history.state.sgAccount;
  const p = shownAs && await store.current();
  if (p && p.account !== shownAs) {
    history.replaceState(null, "", location.pathname);
  }
}

async function readerPage(id) {
  // `#pair=<secret>.<one-time key>`: the owner's QR code that also pairs a new phone.
  const pairing = location.hash.startsWith("#pair=") ? location.hash.slice(6) : null;
  if (pairing) {
    history.replaceState(null, "", location.pathname + location.search);
  }
  try {
    await dropOthersPlace();
    let found = await findAccount(id);
    if (!found && pairing && !(await newestApp(`pair=${pairing}`, (title, text) => readerMessage(title, ...(text ? [text] : []))))) {
      return;
    }
    if (!found && pairing) {
      readerMessage("Pairing this device…");
      try {
        await pairWithLimit(() => store.pair(pairing));
      } catch (e) {
        readerMessage("This device was not paired", pairingFailure(e));
        return;
      }
      const p = await store.current();
      await syncAccount(p).catch(() => p);
      found = await findAccount(id);
    }
    if (!found) {
      if (!(await store.accounts()).length) {
        readerMessage(...signedOutHelp().map((node) => node.textContent));
      } else {
        // The hub answers alike for a deleted book and another library's (it tells
        // nothing about publications a device may not read).
        readerMessage("This book does not open here",
          "Its library may have deleted it, or it is from a library this account does not belong to. In that case sign in with the address your library's admin gave you: Add account, in the menu at the right of the top bar.");
        await offerOthers();
      }
      return;
    }
    if (found.elsewhere) {
      const other = found.elsewhere;
      readerMessage(`This book is in ${shortAddress(other)}`,
        `You are reading as ${accountName(await store.current())}. The book is on the shelf of ${accountName(other)}, also on this device.`);
      document.querySelector("article.reader .text").lastElementChild.before(el("p", {}, switchButton(other, "Switch and open")));
      return;
    }
    if (!found.sealed) {
      const shelfItem = (await store.shelf(found.p)).find((i) => i.publication === id);
      if (shelfItem && shelfItem.kind === "file") {
        readerMessage(`Open the book file of “${shelfItem.title}”`, "This book is on your shelf as a book file: the hub has no copy. Open the file on this device with Open file at the top of the Bookshelf.");
        return;
      }
      if (!shelfItem) {
        goneFromHub();
        return;
      }
      const kept = await keptCopy(found.p, shelfItem);
      if (kept) {
        location.replace(`${base}/r/${kept}${location.search}${location.hash}`);
        return;
      }
      await askLibrary(found.p, shelfItem);
      return;
    }
    const opened = await bookKey(found.p, id, found.sealed);
    if (opened.message) {
      readerMessage(...opened.message);
      return;
    }
    const p = opened.p;
    const key = opened.key;
    const sealed = found.sealed;
    const copy = found.copy;
    let item = (await store.shelf(p)).find((i) => (copy
      ? i.content_key === copy.content_key
      : i.publication === id || (found.kept && i.content_key === found.kept)));
    if (found.kept && !item) {
      // A kept earlier publication of a book that left the shelf: not put back on it.
      readerMessage("This book is no longer on your shelf", "Its copy on this device goes at the next sync.");
      return;
    }
    if (!copy && item) {
      // A book file's copy of the same book on this device opens without the hub.
      const other = (await store.copies(p)).find((x) => x.publication !== id && x.content_key === item.content_key);
      if (other) {
        location.replace(`${base}/r/${other.publication}${location.search}${location.hash}`);
        return;
      }
      // So does an earlier publication of it kept whole here.
      const kept = item.publication === id ? await keptCopy(p, item) : null;
      if (kept) {
        location.replace(`${base}/r/${kept}${location.search}${location.hash}`);
        return;
      }
    }
    const wasm = await import("./pkg/shelfgauge.js");
    await wasm.default();
    const reader = new wasm.Reader(await c.openBlob(key, c.unhex(id), "manifest", sealed));
    const book = new Book(p, id, key, reader, copy);
    if (!item) {
      // A member opening a link: the book goes on their shelf (the library's
      // publication; the book key stays in its header).
      item = {
        authors: (book.summary.authors || []).join(", "),
        book_key: null,
        content_key: book.summary.content_key,
        format_version: c.FORMAT_VERSION,
        // The library's mark (its id), as the library writes it.
        instance: p.library,
        kind: copy ? "file" : "upload",
        publication: id,
        title: book.summary.title || "",
        updated_at: Math.floor(Date.now() / 1000),
      };
      // Its own shelf entry (personal: the library does not learn of it).
      try {
        await store.write(p, "shelf_item", c.contentId(c.unbase64url(item.content_key)), item);
        store.push(p).catch(() => {});
      } catch (e) {
        if (!(e instanceof store.NoPersonalKey)) {
          throw e;
        }
      }
    }
    if (book.summary.content_key !== item.content_key) {
      // Marks would be filed under another book.
      readerMessage("This book could not be opened", "Its shelf entry does not match the published book. Publish it again from your library.");
      return;
    }
    const downloaded = await downloadBook(book);
    if (downloaded === "gone") {
      await askLibrary(p, item);
      return;
    }
    if (downloaded === null) {
      return;
    }
    const params = new URLSearchParams(location.search);
    const share = params.has("progress") ? Number(params.get("progress")) : NaN;
    if (!(Number.isFinite(share) && share >= 0 && share <= SHARE_SCALE) && !params.has("part") && !params.has("find") && !location.hash) {
      // Opened from the shelf: where the reader left off on this device, at once; a
      // newer place from another device comes with the pull in the background
      // (`opening`).
      opening = { base: await store.get(p, "position", c.contentId(c.unbase64url(item.content_key))), touched: false, skip: false, pulled: null };
      opening.pulled = store.pull(p).catch((e) => {
        if (e instanceof store.Unpaired) {
          dropAccount(p);
        } else if (!unreachable(e) && !(e instanceof store.HubFull)) {
          console.error(e);
        }
      });
      const address = positionAddress(reader, opening.base);
      if (address) {
        history.replaceState(null, "", address);
      }
    }
    if (takenDown.has(id)) {
      sayTakenDown();
      return;
    }
    view = { book, item, p, index: -1 };
    prepareReader(book, item, p);
    linkBookCard(p, item);
    await parts.open();
    if (opening) {
      watchOpening(view);
    }
  } catch (e) {
    if (e instanceof store.Unpaired) {
      const p = await store.current();
      if (p) {
        await dropAccount(p);
      }
      return;
    }
    if (!unreachable(e)) {
      console.error(e);
    }
    if (takenDown.has(id)) {
      sayTakenDown();
    } else if (unreachable(e)) {
      notOnDevice(id);
    } else {
      readerMessage("The book could not be opened", String(e.message || e));
    }
  }
}

/**
 * `/open`: a book file handed to the installed app — by the system (`file_handlers`,
 * through `launchQueue`) or shared to it (`share_target`: the Service Worker kept it,
 * `?shared=1`). Shows the shelf and opens the file. Also `/?shared=lost` (a share
 * that no Service Worker took).
 */
function openPage() {
  const shared = new URLSearchParams(location.search).get("shared");
  history.replaceState(null, "", `${base}/`);
  shelfPage();
  if ("launchQueue" in window) {
    window.launchQueue.setConsumer(async (launch) => {
      if (launch.files && launch.files.length) {
        openBookFile(await launch.files[0].getFile());
      }
    });
  }
  if (shared === "1") {
    takeShared().catch((e) => {
      console.error(e);
      setFileStatus("The shared file could not be opened. Use Open file instead.", true);
    });
  } else if (shared) {
    setFileStatus("The shared file did not arrive. Open shelfgauge once while connected, then share the file again (or use Open file).", true);
  }
}

/** Opens the book file the Service Worker kept from a share, and forgets it. */
async function takeShared() {
  const cache = await caches.open("shelfgauge-shared");
  const key = `${base}/shared-file`;
  const response = await cache.match(key);
  await cache.delete(key);
  if (!response) {
    return;
  }
  const name = decodeURIComponent(response.headers.get("X-File-Name") || "book.sgbook");
  openBookFile(new File([await response.blob()], name));
}

/**
 * Checks the hub's protocol (`GET /api/info`) once the page is up: a reader kept by
 * the service worker from an older version, on a hub that no longer takes it, says
 * so instead of failing call by call. Offline, nothing is said.
 */
async function checkProtocol() {
  const info = await store.api("info").then((r) => (r.ok ? r.json() : null)).catch(() => null);
  hubInfo = info;
  const range = info && info.protocol;
  if (!range || (range.min <= store.PROTOCOL && store.PROTOCOL <= range.max)) {
    await hubMessages(info);
    return;
  }
  const reload = el("button", { type: "button" }, "Reload");
  reload.addEventListener("click", () => location.reload());
  const text = store.PROTOCOL < range.min
    ? "This hub runs a newer shelfgauge than this page: reload it to update the reader."
    : "This hub runs an older shelfgauge than this page; reload it, or ask the hub's operator.";
  // Before the app, not in it: a page drawn later replaces what the app holds.
  document.getElementById("hub-app").before(notice(text, { error: true, action: reload }));
}

/** A value of this browser's local storage (null when it cannot be read). */
function localValue(key) {
  try {
    return localStorage.getItem(key);
  } catch (e) {
    return null;
  }
}

/** Keeps a value in this browser's local storage, if it can. */
function keepLocal(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch (e) {
    // Private windows may refuse: the line shows again next time.
  }
}

/** The local storage keys of what this browser has seen. */
const SEEN_NOTICE = "sg-hub-notice-seen";
const SEEN_TERMS = "sg-hub-terms-seen";

/**
 * At start, above the app: the operator's message (once per message, until
 * dismissed), and the terms of use when the hub names a version this browser has not
 * dismissed: "changed" for a signed-in person, and on the sign-in and invite pages.
 */
async function hubMessages(info) {
  if (!info) {
    return;
  }
  const app = document.getElementById("hub-app");
  const message = hubNotice(info);
  if (message && localValue(SEEN_NOTICE) !== String(message.at) && route !== "/device") {
    app.before(notice(`From the hub's operator: ${message.text}`, { dismiss: () => keepLocal(SEEN_NOTICE, String(message.at)) }));
  }
  const operator = info.operator || {};
  const version = typeof operator.terms_version === "string" ? operator.terms_version : "";
  if (!version || operator.terms !== true || localValue(SEEN_TERMS) === version) {
    return;
  }
  const signingIn = route === "/signin" || route === "/invite" || route === "/recover";
  if (!signingIn && !(await store.accounts().catch(() => [])).length) {
    return;
  }
  const seen = localValue(SEEN_TERMS);
  const text = seen === null
    ? `This hub has terms of use (version ${version}).`
    : `The hub's terms of use changed (version ${version}).`;
  const link = el("a", { href: `${base}/terms` }, "Read them");
  app.before(notice(text, { action: link, dismiss: () => keepLocal(SEEN_TERMS, version) }));
}

showFlash();
// The avatar leads away from a letter begun in Mail: asked about first.
document.querySelector(".account-link")?.addEventListener("click", (event) => {
  if (mail.hasDraft() && !confirm("You began a letter. Drop it and leave?")) {
    event.preventDefault();
  }
});
showAccountMenu().catch((e) => console.error(e));
store.onAccountChange(accountChanged);
if (route === "/pair") {
  pairPage();
} else if (route === "/recover") {
  recoverPage();
} else if (route === "/signin") {
  // Back to the page that asked to sign in: only a library's look-up (`/to#…`).
  const then = new URLSearchParams(location.search).get("then");
  signinPage(then && /^\/to(#[^\s]*)?$/.test(then) ? `${base}${then}` : null);
} else if (route === "/to") {
  findPage({ el, show, dropAccount, pageTabs });
} else if (route === "/invite") {
  invitePage();
} else if (route.startsWith("/r/")) {
  readerPage(route.slice(3));
} else if (route === "/device") {
  devicePage();
} else if (route === "/mail") {
  mail.mailPage({ el, show, syncAccount, dropAccount });
} else if (route === "/showcase") {
  showcasePage({ el, icon, show, notice, syncAccount, libraryName, unreachable, signedOut: signedOutHelp, dropAccount, pageTabs });
} else if (route === "/open" || new URLSearchParams(location.search).has("shared")) {
  openPage();
} else {
  shelfPage();
}
checkProtocol().catch((e) => console.error(e));
