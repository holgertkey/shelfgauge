// shelfgauge hub: the reader app's Service Worker (served at {{ base }}/sw.js with
// this hub's base path and asset version filled in; src/hub/shell.rs).
//
// Offline reading:
// - the app's pages (`/`, `/pair`, `/showcase`, `/to`, `/mail`, `/r/<id>`): static per version, served from the
//   cache (every /r/<id> is the same page), so pages and files are of one version; a
//   new version takes over only when the shelf page asks (no open book switches);
//   Each page is served with the other hubs this browser's accounts read from (V3 Phase
//   59) in its `connect-src`, from the lists the app keeps in READS (store.js);
// - the app's files: precached per version, served from the cache;
// - the reading fonts (`/assets/fonts/`): not precached (installing the app would
//   download them all); a font file is kept in FONTS once the reader draws it, or when
//   the page's books ahead are in (`keep-fonts`, hub.js), and
//   served from there, across app versions; a copy of a version this worker does not
//   list is dropped when it takes over;
// - publication blobs: parts and images never change (a changed book is a new
//   publication), so they are served from the cache once fetched; so is the manifest,
//   at once (a book on the device never waits for the hub), and the hub is asked for
//   it in the background (it counts the fetch as an opening): a takedown (`410`)
//   deletes the copies and tells the open pages (`{ type: "taken-down" }`); a reverse
//   proxy's 5xx for a hub that is down, or a hub that no longer has it (`404`: expired
//   or deleted there) leave the copy, which stays as long as the book is on the shelf
//   (the app drops the copies of books that left it). Without a copy the manifest is
//   awaited from the network. Copies other libraries share (`/api/lent/`, V3 Phase
//   52) alike: one gone from the hub, or whose access ended (`401`), stays here;
// - the rest of the API: always the network;
// - a book file shared to the installed app (`share_target`, `POST /share`): kept in
//   the cache SHARED for the app to open, answered with `303` to `/open?shared=1`.
// A full storage never breaks reading online: what cannot be cached is still served.
// Only ciphertext is cached; the app deletes the copies of books that left the shelf
// (and of every book on Remove downloaded books).
"use strict";

const BASE = "{{ base }}";
const VERSION = "{{ version }}";
const SHELL = `shelfgauge-shell-${VERSION}`;
const BLOBS = "shelfgauge-blobs";
// A book file shared to the app, until the page takes it (hub.js).
const SHARED = "shelfgauge-shared";
// The reading fonts drawn so far, each under its path and version.
const FONTS = "shelfgauge-fonts";
const FONT_VERSIONS = new Map([
{%- for (file, version) in fonts %}
  [`${BASE}/assets/{{ file }}`, "{{ version }}"],
{%- endfor %}
]);
// The other hubs each account here reads from (store.js `refreshReads`).
const READS = "shelfgauge-reads";
const ORIGIN = /^https?:\/\/[a-z0-9.-]+(:[0-9]{1,5})?$/;
// The reading view is the same page for every publication: cached once, under this.
const READER = `${BASE}/r/00000000000000000000000000000000`;
const HOME = `${BASE}/`;
// The letters' page (V3 Phase 53.2): the reader's layout, a shell of its own.
const MAIL = `${BASE}/mail`;
const FILES = [
{%- for file in files %}
  `${BASE}/assets/{{ file }}`,
{%- endfor %}
];

self.addEventListener("install", (event) => {
  event.waitUntil((async () => {
    const cache = await caches.open(SHELL);
    await cache.addAll([HOME, READER, MAIL, ...FILES]);
    // A new version waits until the shelf page asks for it (hub.js): an open book
    // keeps the version it was opened with (its later imports come from that cache).
  })());
});

self.addEventListener("message", (event) => {
  if (event.data === "activate") {
    self.skipWaiting();
  } else if (event.data && event.data.type === "keep-fonts") {
    // The page's books ahead are in (hub.js): every reading font not kept yet.
    event.waitUntil(keepFonts());
  }
});

/** Fetches and keeps every reading font of this version not kept yet. */
async function keepFonts() {
  const cache = await caches.open(FONTS);
  for (const [path, version] of FONT_VERSIONS) {
    const key = `${path}?v=${version}`;
    if (await cache.match(key)) {
      continue;
    }
    try {
      const response = await fetch(path);
      if (response.ok && (response.headers.get("Content-Type") || "").startsWith("font/")) {
        await keep(cache, key, response);
      }
    } catch (e) {
      return; // Out of reach: the rest when the reader draws them.
    }
  }
}

self.addEventListener("activate", (event) => {
  event.waitUntil((async () => {
    for (const name of await caches.keys()) {
      if (name.startsWith("shelfgauge-shell-") && name !== SHELL) {
        await caches.delete(name);
      }
    }
    const fonts = await caches.open(FONTS);
    for (const old of await fonts.keys()) {
      const url = new URL(old.url);
      if (FONT_VERSIONS.get(url.pathname) !== url.searchParams.get("v")) {
        await fonts.delete(old);
      }
    }
    await self.clients.claim();
  })());
});

const BLOB = /^\/api\/(pub|lent)\/[0-9a-f]{32}\/(manifest|p\/[0-9]+|i\/[0-9]+)$/;
const PAGE = /^\/(pair|open|device|signin|invite|recover|showcase|to|mail|r\/[0-9a-f]{32})?$/;

self.addEventListener("fetch", (event) => {
  const request = event.request;
  const url = new URL(request.url);
  const ours = url.pathname.startsWith(`${BASE}/`) || url.pathname === BASE;
  if (request.method === "POST" && url.origin === self.location.origin && url.pathname === `${BASE}/share`) {
    event.respondWith(share(request));
    return;
  }
  if (request.method !== "GET" || url.origin !== self.location.origin || !ours) {
    return;
  }
  const path = url.pathname.slice(BASE.length) || "/";
  if (request.mode === "navigate") {
    if (PAGE.test(path) || url.pathname === BASE) {
      const shell = path.startsWith("/r/") ? READER : path === "/mail" ? MAIL : HOME;
      event.respondWith((async () => {
        const kept = await caches.match(shell, { cacheName: SHELL });
        return kept ? withReads(kept) : fetch(request);
      })());
    }
  } else if (path.startsWith("/assets/fonts/") && FONT_VERSIONS.has(url.pathname)) {
    event.respondWith(font(request, url));
  } else if (path.startsWith("/assets/")) {
    event.respondWith((async () => (await caches.match(url.pathname, { cacheName: SHELL })) || fetch(request))());
  } else if (BLOB.test(path)) {
    // The reader asks for the kept manifest of a book it has open in this tab already.
    event.respondWith(blob(event, request, url, path.endsWith("/manifest")));
  }
});

/** The other hubs the accounts of this browser read from (origins). */
async function reads() {
  const origins = new Set();
  const cache = await caches.open(READS);
  for (const key of await cache.keys()) {
    const kept = await cache.match(key).then((r) => r.json()).catch(() => ({}));
    (kept.origins || []).filter((o) => ORIGIN.test(o)).forEach((o) => origins.add(o));
  }
  return [...origins];
}

/**
 * The app's page `kept` with the hubs of `reads` in its Content-Security-Policy, and in
 * `data-reads` of its body, where the app sees what this very page may reach.
 */
async function withReads(kept) {
  const origins = (await reads().catch(() => [])).join(" ");
  if (!origins) {
    return kept;
  }
  const headers = new Headers(kept.headers);
  const policy = headers.get("Content-Security-Policy") || "";
  headers.set("Content-Security-Policy", policy.replace("connect-src 'self'", `connect-src 'self' ${origins}`));
  // The body here is as decoded.
  headers.delete("Content-Encoding");
  headers.delete("Content-Length");
  const page = (await kept.text()).replace("<body ", `<body data-reads="${origins}" `);
  return new Response(page, { status: kept.status, headers });
}

/** Stores a copy; a full storage only means no offline copy. */
async function keep(cache, key, response) {
  try {
    await cache.put(key, response);
  } catch (e) {
    // Not kept.
  }
}

/** A reading font: the kept copy of this version, else the network's (then kept). */
async function font(request, url) {
  const cache = await caches.open(FONTS);
  const key = `${url.pathname}?v=${FONT_VERSIONS.get(url.pathname)}`;
  const cached = await cache.match(key);
  if (cached) {
    return cached;
  }
  const response = await fetch(request);
  if (response.ok && (response.headers.get("Content-Type") || "").startsWith("font/")) {
    await keep(cache, key, response.clone());
  }
  return response;
}

/** The network's answer, or null after `ms` or on a network error. */
function within(request, ms) {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(null), ms);
    fetch(request).then((response) => {
      clearTimeout(timer);
      resolve(response);
    }, () => {
      clearTimeout(timer);
      resolve(null);
    });
  });
}

/**
 * Whether `response` is a blob of the hub (ciphertext). A proxy in between may answer
 * `200` with its own HTML page (ngrok's free-plan warning, a Wi-Fi sign-in page):
 * never kept, and a copy kept by an older worker is not served.
 */
function isBlob(response) {
  return response.ok && response.headers.get("Content-Type") === "application/octet-stream";
}

/** Deletes every kept blob of the publication of blob `key` (a takedown). */
async function dropPublication(cache, key) {
  const prefix = key.slice(0, key.lastIndexOf("/"));
  for (const old of await cache.keys()) {
    if (old.url.startsWith(`${prefix}/`)) {
      await cache.delete(old);
    }
  }
}

/**
 * The hub asked for a manifest served from the copy: kept again when it answers with
 * it; a takedown (`410`) deletes the copies and tells the open pages.
 */
async function revalidate(request, cache, key) {
  let response;
  try {
    response = await fetch(request);
  } catch (e) {
    return; // Out of reach: the copy stays.
  }
  if (isBlob(response)) {
    await keep(cache, key, response);
  } else if (response.status === 410) {
    await dropPublication(cache, key);
    const publication = (key.match(/\/api\/(?:pub|lent)\/([0-9a-f]{32})\//) || [])[1];
    for (const client of await self.clients.matchAll({ type: "window" })) {
      client.postMessage({ type: "taken-down", publication });
    }
  }
}

async function blob(event, request, url, manifest) {
  const cache = await caches.open(BLOBS);
  const key = url.origin + url.pathname;
  let cached = await cache.match(key);
  if (cached && !isBlob(cached)) {
    await cache.delete(key);
    cached = undefined;
  }
  if (!manifest) {
    if (cached) {
      return cached;
    }
    const response = await fetch(request);
    if (isBlob(response)) {
      await keep(cache, key, response.clone());
    }
    return response;
  }
  if (cached) {
    // At once; the hub in the background.
    event.waitUntil(revalidate(request.clone(), cache, key));
    return cached;
  }
  const response = await within(request, 60000);
  if (response && isBlob(response)) {
    await keep(cache, key, response.clone());
    return response;
  }
  if (response && response.status === 410) {
    // Taken down by the hub's operator: so are the parts kept here.
    await dropPublication(cache, key);
  }
  return response || fetch(request);
}

/** Keeps a shared book file for the page (the first file of the form) and sends the
 * browser to `/open`, which opens it. */
async function share(request) {
  let shared = "none";
  try {
    const form = await request.formData();
    const file = form.getAll("book").find((f) => f && typeof f.arrayBuffer === "function");
    if (file) {
      const cache = await caches.open(SHARED);
      await cache.put(`${BASE}/shared-file`, new Response(file, {
        headers: { "Content-Type": "application/octet-stream", "X-File-Name": encodeURIComponent(file.name || "book.sgbook") },
      }));
      shared = "1";
    }
  } catch (e) {
    shared = "lost";
  }
  return Response.redirect(`${self.location.origin}${BASE}/open?shared=${shared}`, 303);
}
