// Debug builds only (the app's pages include this script then): `window.sgLog(...)`
// sends lines to the hub's log (`POST /debug/log`, `src/hub/client_log.rs`), for checks
// of intermediate builds on a phone through the staging hub. Lines are batched for
// half a second; each starts with this page's random tag and the seconds since it
// loaded. Errors, unhandled rejections, taps (not where) and the page going hidden or
// shown are logged too.
(() => {
  "use strict";
  const meta = document.querySelector('meta[name="sg-log"]');
  if (!meta) {
    return;
  }
  const url = meta.content;
  const tag = Math.random().toString(36).slice(2, 6);
  const start = performance.now();
  let queue = [];
  let timer = 0;

  function flush() {
    clearTimeout(timer);
    timer = 0;
    if (!queue.length) {
      return;
    }
    const body = queue.join("\n");
    queue = [];
    fetch(url, {
      method: "POST",
      body,
      keepalive: true,
      headers: { "Content-Type": "text/plain" },
    }).catch(() => {});
  }

  function show(part) {
    if (typeof part === "string") {
      return part;
    }
    try {
      return JSON.stringify(part);
    } catch (e) {
      return String(part);
    }
  }

  window.sgLog = (...parts) => {
    const seconds = ((performance.now() - start) / 1000).toFixed(3);
    queue.push(`[${tag} ${seconds}] ${parts.map(show).join(" ")}`);
    if (!timer) {
      timer = setTimeout(flush, 500);
    }
  };

  window.addEventListener("error", (event) => {
    window.sgLog("error", event.message, `${event.filename}:${event.lineno}:${event.colno}`);
  });
  window.addEventListener("unhandledrejection", (event) => {
    window.sgLog("rejection", String(event.reason && (event.reason.stack || event.reason)));
  });
  window.addEventListener("pagehide", flush);
  document.addEventListener("pointerdown", () => window.sgLog("tap"), true);
  document.addEventListener("visibilitychange", () => {
    window.sgLog(document.visibilityState);
    if (document.visibilityState === "hidden") {
      flush();
    }
  });
  // What a slow database waits for: a transaction or an opening of IndexedDB that takes
  // over a second is logged, and again when it ends. Every other page of the reader that
  // runs (another tab) then names what it holds, and a write to a database of its own
  // tells whether the browser's storage as a whole is busy.
  const SLOW_MS = 1000;
  const held = new Map();
  let last = 0;
  const pages = "BroadcastChannel" in window ? new BroadcastChannel("shelfgauge-debug") : null;
  const plainOpen = IDBFactory.prototype.open;
  const plainTransaction = IDBDatabase.prototype.transaction;
  // Account ids stay out of the log.
  const short = (name) => String(name).replace(/[0-9a-f]{8,}/g, "…");
  const since = (at) => `${Math.round(performance.now() - at)} ms`;
  const holds = () => [...held.values()].map((h) => `${h.what} ${since(h.at)}`).join("; ") || "nothing";

  function probe() {
    const at = performance.now();
    const request = plainOpen.call(indexedDB, "shelfgauge-debug", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("probe");
    request.onsuccess = () => {
      const opened = since(at);
      const t = plainTransaction.call(request.result, ["probe"], "readwrite");
      t.objectStore("probe").put(1, "probe");
      t.oncomplete = () => {
        window.sgLog("another database: opened in", opened, "written in", since(at));
        request.result.close();
      };
    };
  }

  /** Follows one wait named `what`; the function returned ends it. */
  function follow(what) {
    const key = (last += 1);
    const at = performance.now();
    let slow = false;
    held.set(key, { what, at });
    const timer = setTimeout(() => {
      slow = true;
      window.sgLog("database waits:", what, "| this page holds", holds());
      pages?.postMessage(tag);
      probe();
    }, SLOW_MS);
    return (how) => {
      clearTimeout(timer);
      if (held.delete(key) && slow) {
        window.sgLog("database", how, "after", since(at), what);
      }
    };
  }

  IDBFactory.prototype.open = function (name, ...rest) {
    const request = plainOpen.call(this, name, ...rest);
    const end = follow(`open ${short(name)}`);
    request.addEventListener("success", () => end("opened"));
    request.addEventListener("error", () => end("failed"));
    return request;
  };
  IDBDatabase.prototype.transaction = function (stores, mode, ...rest) {
    const t = plainTransaction.call(this, stores, mode, ...rest);
    const end = follow(`${short(this.name)} ${[].concat(stores).join()} ${mode || "readonly"}`);
    t.addEventListener("complete", () => end("done"));
    t.addEventListener("abort", () => end("aborted"));
    return t;
  };
  pages?.addEventListener("message", (event) => {
    window.sgLog("asked by", event.data, "|", document.visibilityState, "holds", holds());
  });
  window.addEventListener("pagehide", (event) => {
    window.sgLog("left, kept for Back:", event.persisted, "| holds", holds());
    flush();
  });
  window.addEventListener("pageshow", (event) => event.persisted && window.sgLog("shown again"));

  // The page itself busy (its code, not the database or the network).
  try {
    new PerformanceObserver((list) => {
      for (const task of list.getEntries()) {
        if (task.duration > 500) {
          window.sgLog("page busy for", Math.round(task.duration), "ms");
        }
      }
    }).observe({ type: "longtask", buffered: true });
  } catch (e) {
    // Not in this browser.
  }

  window.sgLog(
    "open",
    location.pathname,
    navigator.userAgent,
    `${window.innerWidth}x${window.innerHeight}@${window.devicePixelRatio}`,
  );
})();
