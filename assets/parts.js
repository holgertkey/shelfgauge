// shelfgauge: the way between the parts of a book in the reading view (V3 Phase 53.5).
//
// The book open in a page shows its other parts in the same page, without a new page
// load: reader.js stops (the `AbortSignal` of its start; the position of the part left
// is saved then) and starts again on the new part. A jump (the contents, a note, a
// search hit, the track, a list's place) is a new history entry; reading on into the
// next or the previous part replaces the entry, so Back returns from a jump and leaves
// the book after reading through it in one step. A swap that fails loads the address
// as a page.
//
// What a side knows of its book comes from its provider (`init`): the hub's reader app
// renders a part on the device (assets/hub/hub.js), the library's page takes it from
// the server's page of that part (assets/read.js); everything else here knows nothing
// of where the part comes from.
"use strict";

window.shelfgaugeParts = (() => {
  /**
   * Debug builds of the hub (`window.sgLog`): reader.js's listeners on `window` and
   * `document` counted while they are registered, and one without a `signal` logged
   * (it would outlive its part). `window.sgListeners()` gives the count
   * (hub_parts_smoke.mjs).
   */
  function guardListeners() {
    if (!window.sgLog) {
      return;
    }
    let count = 0;
    const add = EventTarget.prototype.addEventListener;
    EventTarget.prototype.addEventListener = function guarded(type, listener, options) {
      if ((this === window || this === document) && /\/reader\.js/.test(new Error().stack || "")) {
        const signal = options && typeof options === "object" ? options.signal : undefined;
        if (signal) {
          count++;
          add.call(signal, "abort", () => count--, { once: true });
        } else {
          window.sgLog("reader.js listener without a signal", type);
        }
      }
      return add.call(this, type, listener, options);
    };
    window.sgListeners = () => count;
  }

  /**
   * Puts back what a part's view changed outside the text, as a new page has it: the
   * way back, the search of another address, the data of the part, the phone's
   * sidebar.
   */
  function resetPart() {
    for (const link of document.querySelectorAll(".back-to-text")) {
      link.hidden = true;
      link.removeAttribute("href");
    }
    // Its x, and the status line shows the track again (reader.js `markReturn`).
    for (const close of document.querySelectorAll(".return-close")) {
      close.hidden = true;
    }
    document.querySelector(".status-line").classList.remove("returning");
    const article = document.querySelector("article.reader");
    delete article.dataset.savedPosition;
    delete article.dataset.progressStart;
    delete article.dataset.progressEnd;
    document.querySelector(".status-line .track").hidden = true;
    if (!new URLSearchParams(location.search).get("find")) {
      document.querySelector(".find-input").value = "";
      const tab = document.querySelector('.reader-tabs a[data-tab="find"]');
      const panel = document.getElementById("tab-find");
      tab.hidden = true;
      panel.hidden = true;
      tab.classList.remove("active");
      panel.classList.remove("active");
      tab.querySelector(".tab-count").textContent = "";
      const results = panel.querySelector(".find-results");
      if (results) {
        const empty = document.createElement("div");
        empty.className = "find-results";
        empty.dataset.tabCount = "";
        empty.dataset.tabTitle = "Search results";
        results.replaceWith(empty);
      }
    }
    // A phone's sidebar lies over the text: closed, so the part is seen.
    if (window.matchMedia("(max-width: 48rem)").matches && document.body.classList.contains("sidebar-shown")) {
      document.body.classList.remove("sidebar-shown");
      document.querySelector(".sidebar-toggle")?.setAttribute("aria-expanded", "false");
    }
  }

  /**
   * After a swap, as on a new page: the focus back at the page's start (a link
   * clicked may have it), and the part said to a screen reader (the parts' bar's
   * `Part n of m` and the head's part title).
   */
  function announcePart() {
    if (document.activeElement instanceof HTMLElement && document.activeElement !== document.body) {
      document.activeElement.blur();
    }
    let status = document.querySelector(".part-status");
    if (!status) {
      status = document.createElement("p");
      status.className = "visually-hidden part-status";
      status.setAttribute("role", "status");
      status.lang = "en";
      document.querySelector("article.reader").prepend(status);
    }
    const label = document.querySelector(".reader-nav .muted")?.textContent.trim() || "";
    const title = (document.querySelector(".reader-head .part-title")?.textContent || "").replace(/^\s*·\s*/, "").trim();
    status.textContent = `${label}${title ? `: ${title}` : ""}`;
  }

  /** The main-text block at `share` within the rendered part (reader.js's rule). */
  function blockAtShare(text, progress, share) {
    let total = 0;
    const leaves = [];
    const block = /^b[1-9][0-9]*$/;
    for (const leaf of text.querySelectorAll("[id]")) {
      const isLeaf = block.test(leaf.id) && !Array.from(leaf.querySelectorAll("[id]")).some((e) => block.test(e.id));
      if (!isLeaf || leaf.closest(".notes")) {
        continue;
      }
      leaves.push([leaf, total]);
      total += leaf.textContent.length;
    }
    const target = progress.end > progress.start ? ((share - progress.start) / (progress.end - progress.start)) * total : 0;
    let found = leaves.length ? leaves[0][0] : null;
    for (const [leaf, chars] of leaves) {
      if (chars > target) {
        break;
      }
      found = leaf;
    }
    return found;
  }

  /**
   * The place at the window's scroll `y` in the text shown: `{ y, block, by }`, the
   * block there and how far into it. Images come without their sizes after the text, so
   * a height alone would be another place in a part just shown.
   */
  function placeAt(y) {
    let found = null;
    let by = 0;
    for (const el of document.querySelectorAll("article.reader .text [id]")) {
      if (/^b[1-9][0-9]*$/.test(el.id)) {
        const top = el.getBoundingClientRect().top + window.scrollY;
        if (top > y) {
          break;
        }
        found = el.id;
        by = y - top;
      }
    }
    return { y, block: found, by };
  }

  /** Puts the window back at a place of `placeAt`. */
  function scrollToPlace(place) {
    const el = place.block && document.getElementById(place.block);
    const top = el ? el.getBoundingClientRect().top + window.scrollY + place.by : place.y;
    window.scrollTo({ top, behavior: "instant" });
  }

  /**
   * Starts the way between parts with `provider`:
   * - `samePart()`: whether the address (after Back or Forward) shows the part
   *   already shown (the browser only scrolls then);
   * - `render({ stop })`: fills the reading view for the address and resolves once
   *   it is in; it calls `stop()` right before it replaces what is shown (a swap that
   *   came after a start stops the reader again);
   * - `reset()`: the side's own cleanups before a swap.
   * Gives `start()` (reader.js started on the part the page came with), `open()` (the
   * address's part rendered and shown, awaited), `navigate(href, { replace })`
   * (another address in the page, resolves when it is shown), `stop()` (the reader
   * stopped, its position saved) and `close()` (stopped for good: every navigation
   * loads a page again).
   */
  function init(provider) {
    guardListeners();
    let controller = null;
    let closed = false;
    // The swaps in turn.
    let swapping = Promise.resolve();
    let waiting = 0;
    // The scroll of the part shown and its address: read at a Back or Forward, when the
    // address is the new one already.
    let last = { href: location.href, y: 0 };
    // Where the entries left were, by their addresses (Back, then Forward again). An
    // entry left by a link has its place in `history.state` too, for a page loaded anew.
    const places = new Map();

    function noteScroll() {
      if (waiting === 0) {
        last = { href: location.href, y: window.scrollY };
      }
    }

    function stop() {
      if (controller) {
        controller.abort();
      }
    }

    /**
     * Starts reader.js on the part shown; `placed`: at a place put back after it, not
     * at the address's block.
     */
    function start({ placed = false } = {}) {
      controller = new AbortController();
      window.shelfgaugeReader.start(controller.signal, { placed });
    }

    /**
     * Shows the address's part and starts reader.js on it; `place`: where to put the
     * window back (an entry of the history), else the address's block, else the top.
     */
    async function show({ place = null } = {}) {
      await provider.render({ stop });
      // As a page load: the browser goes to the address's block (or the top) before
      // reader.js starts, which then puts the line of a saved place or of `?o=` exactly
      // (a block scrolled to after the start would move that line under the top bar,
      // and the place saved next would be the block before).
      const target = location.hash && document.getElementById(decodeURIComponent(location.hash.slice(1)));
      if (!place) {
        if (target) {
          target.scrollIntoView();
        } else {
          window.scrollTo({ top: 0, behavior: "instant" });
        }
      }
      start({ placed: Boolean(place) });
      // An entry of the history: its scroll, as the browser puts it back.
      if (place) {
        scrollToPlace(place);
      }
    }

    /** Shows the address's part in turn after the swaps before; a failure loads it anew. */
    function swap(options = {}) {
      waiting += 1;
      swapping = swapping.then(async () => {
        try {
          resetPart();
          provider.reset();
          await show(options);
          announcePart();
        } catch (e) {
          console.error(e);
          location.reload();
        }
        waiting -= 1;
        noteScroll();
      });
      return swapping;
    }

    /** Another address of this book in the page: a new entry, or this one replaced. */
    function navigate(href, { replace = false } = {}) {
      // Stopped at the part left, its address and text still there: the position saved.
      stop();
      if (replace) {
        history.replaceState(null, "", href);
      } else {
        history.pushState(null, "", href);
      }
      return swap();
    }

    /**
     * reader.js's and app.js's navigations (`window.shelfgaugeGo`) and the links of
     * this book: another part, or this one at another address (a list's place, a
     * search hit), is shown in the page. False for anything else (another page, or
     * only another block of this address, which the browser scrolls to).
     */
    function go(href, { sequential = false } = {}) {
      if (closed || !controller) {
        return false;
      }
      const url = new URL(href, location.href);
      if (url.origin !== location.origin || url.pathname !== location.pathname) {
        return false;
      }
      if (url.search === location.search) {
        if (waiting === 0) {
          return false;
        }
        // Pressed again while that part is on its way.
        history.replaceState(history.state, "", url.href);
        return true;
      }
      if (waiting === 0) {
        // The place of the entry left, for Back.
        const place = placeAt(window.scrollY);
        places.set(location.href, place);
        history.replaceState(Object.assign({}, history.state, { sgPlace: place }), "");
      }
      navigate(url.href, { replace: sequential });
      return true;
    }

    /** A link of this book clicked (after reader.js's own handlers, which may take it). */
    function partLink(event) {
      if (event.defaultPrevented || event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) {
        return;
      }
      const a = event.target instanceof Element && event.target.closest("a[href]");
      if (!a || (a.target && a.target !== "_self") || a.hasAttribute("download")) {
        return;
      }
      if (go(a.href, { sequential: a.matches(".reader-nav a[rel='next'], .reader-nav a[rel='prev']") })) {
        event.preventDefault();
      }
    }

    /** Back or Forward to an entry of another part (one of this part the browser scrolls). */
    function partBack() {
      if (closed || !controller || provider.samePart()) {
        return;
      }
      // The address is the new one already; the text is still the part left.
      if (waiting === 0) {
        places.set(last.href, placeAt(last.y));
      }
      stop();
      swap({ place: places.get(location.href) || (history.state && history.state.sgPlace) || null });
    }

    window.shelfgaugeGo = go;
    addEventListener("click", partLink);
    addEventListener("popstate", partBack);
    addEventListener("scroll", noteScroll, { passive: true });
    return {
      start,
      open: show,
      navigate,
      stop,
      close() {
        closed = true;
        stop();
      },
    };
  }

  return { init, blockAtShare };
})();
