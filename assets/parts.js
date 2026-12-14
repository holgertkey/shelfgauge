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
// renders a part on the device (assets/hub/hub.js); everything else here knows
// nothing of where the part comes from.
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

  /**
   * Starts the way between parts with `provider`:
   * - `samePart()`: whether the address (after Back or Forward) shows the part
   *   already shown (the browser only scrolls then);
   * - `render({ y, stop })`: fills the reading view for the address and resolves once
   *   it is in; it calls `stop()` right before it replaces what is shown (a swap that
   *   came after a start stops the reader again);
   * - `reset()`: the side's own cleanups before a swap.
   * Gives `open(options)` (the first part, awaited), `navigate(href, { replace })`
   * (another address in the page, resolves when it is shown), `stop()` (the reader
   * stopped, its position saved) and `close()` (stopped for good: every navigation
   * loads a page again).
   */
  function init(provider) {
    // reader.js waits for its start here (once per part shown in this page).
    window.shelfgaugeReaderManual = true;
    guardListeners();
    let controller = null;
    let closed = false;
    // The swaps in turn.
    let swapping = Promise.resolve();

    function stop() {
      if (controller) {
        controller.abort();
      }
    }

    /**
     * Shows the address's part and starts reader.js on it; `y`: the window's scroll to
     * put back (an entry of the history), else the address's block, else the top.
     */
    async function show({ y = null } = {}) {
      await provider.render({ y, stop });
      // As a page load: the browser goes to the address's block (or the top) before
      // reader.js starts, which then puts the line of a saved place or of `?o=` exactly
      // (a block scrolled to after the start would move that line under the top bar,
      // and the place saved next would be the block before).
      const target = location.hash && document.getElementById(decodeURIComponent(location.hash.slice(1)));
      if (y === null) {
        if (target) {
          target.scrollIntoView();
        } else {
          window.scrollTo({ top: 0, behavior: "instant" });
        }
      }
      controller = new AbortController();
      window.shelfgaugeReader.start(controller.signal);
      // An entry of the history: its scroll, as the browser puts it back.
      if (y !== null) {
        window.scrollTo({ top: y, behavior: "instant" });
      }
    }

    /** Shows the address's part in turn after the swaps before; a failure loads it anew. */
    function swap(options = {}) {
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
      if (url.origin !== location.origin || url.pathname !== location.pathname || url.search === location.search) {
        return false;
      }
      // The scroll of the entry left, for Back.
      history.replaceState(Object.assign({}, history.state, { sgY: window.scrollY }), "");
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
      stop();
      const y = history.state && Number.isFinite(history.state.sgY) ? history.state.sgY : null;
      swap({ y });
    }

    window.shelfgaugeGo = go;
    addEventListener("click", partLink);
    addEventListener("popstate", partBack);
    return {
      open: show,
      navigate,
      stop,
      close() {
        closed = true;
        stop();
      },
    };
  }

  return { init };
})();
