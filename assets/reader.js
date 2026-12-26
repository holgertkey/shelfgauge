// shelfgauge reader: bookmarks, marks (selected text with a note), highlights and the
// reading position. Loaded on read pages only; the page works without it (the lists
// are rendered by the server, deleting works with plain forms).
//
// Anchors count Unicode code points into a block's text (the `textContent` of the
// element `id="b<n>"`); JavaScript strings count UTF-16 units, so offsets are
// converted at the edges. The server derives the quote from the anchor itself.
//
// One start per view of a part (`shelfgaugeReaderStart`), made by the way between parts
// (assets/parts.js) in the library and in the hub's reader app: another part of the book
// is shown in the same page, the start's `signal` aborted and a new start made on it. The
// abort takes every listener with it (all are registered with `signal`), stops the
// timers, frames and observers and runs `onAbort`'s cleanups (the position saved,
// what the reader added to the page outside the text removed). Every navigation the
// reader makes itself goes through `go`, which parts.js takes within the book.
"use strict";

// `placed`: the window is put back at an entry's place after the start (Back, Forward),
// not at the address's block.
function shelfgaugeReaderStart(signal, { placed = false } = {}) {
  // Cleanups on abort, in order. Not listeners registered with `signal`: those are
  // removed before the abort event fires.
  const cleanups = [];
  function onAbort(fn) {
    cleanups.push(fn);
  }
  signal.addEventListener("abort", () => {
    for (const fn of cleanups) {
      try {
        fn();
      } catch (e) {
        console.error(e);
      }
    }
  }, { once: true });
  // The timers, frames and observers of an aborted start do nothing.
  const setTimeout = (fn, ms, ...args) => window.setTimeout(() => {
    if (!signal.aborted) {
      fn(...args);
    }
  }, ms);
  const requestAnimationFrame = (fn) => window.requestAnimationFrame((time) => {
    if (!signal.aborted) {
      fn(time);
    }
  });
  const stopped = (Base) => Base && class extends Base {
    constructor(fn) {
      super((...args) => {
        if (!signal.aborted) {
          fn(...args);
        }
      });
      onAbort(() => this.disconnect());
    }
  };
  const ResizeObserver = stopped(window.ResizeObserver);
  const MutationObserver = stopped(window.MutationObserver);
  // A navigation of the reader's own: parts.js shows a part of this book in the page
  // (`shelfgaugeGo` returns true then); `sequential`: the next or the previous part
  // (reading on, not a jump).
  function go(href, { sequential = false } = {}) {
    if (!(window.shelfgaugeGo && window.shelfgaugeGo(href, { sequential }))) {
      window.location.href = href;
    }
  }

  const TAB_KEY = "shelfgauge-reader-tab";
  // Reading position: save after scrolling has stopped for this long...
  const SCROLL_IDLE_MS = 2500;
  // ...and only for a place the reader has stayed at for this long (stray jumps to a
  // footnote or another chapter do not move the position).
  const DWELL_MS = 6000;
  const BLOCK_ID = /^b[1-9][0-9]*$/;
  // Activity extends the screen's wake lock at most this often (setupWakeLock).
  const WAKE_STEP_MS = 5000;
  // Until this time a scroll is a page turn, not the reader's: focus mode keeps the
  // top bar hidden.
  let pageTurnUntil = 0;
  // Until this time a scroll comes from the layout (a reflow, the place put back), not
  // the reader: it is no jump for the reading position.
  let layoutScrollUntil = 0;
  // A scroll this soon after the reader's gesture, or after the last scroll of one (a
  // fling goes on without the finger), is the reader's own (the top bar in focus mode).
  const HAND_SCROLL_MS = 500;

  const article = document.querySelector("article.reader");
  const text = article && article.querySelector(".text");
  if (!article || !text) {
    return;
  }
  // With these set, annotations and the reading position are saved (their URLs on
  // the instance; any value in the hub's reader app).
  const createUrl = article.dataset.annotations;
  const positionUrl = article.dataset.position;
  const maxText = Number(article.dataset.maxText) || Infinity;
  const maxNote = Number(article.dataset.maxNote) || Infinity;

  function storageGet(key) {
    try {
      return sessionStorage.getItem(key);
    } catch (e) {
      return null;
    }
  }

  function storageSet(key, value) {
    try {
      sessionStorage.setItem(key, value);
    } catch (e) {
      // Not remembered.
    }
  }

  function cpLength(s) {
    let n = 0;
    for (const _ of s) {
      n += 1;
    }
    return n;
  }

  // The UTF-16 index of code point `cp` in `s` (its length if past the end).
  function utf16Index(s, cp) {
    let i = 0;
    let n = 0;
    while (i < s.length && n < cp) {
      const c = s.charCodeAt(i);
      i += c >= 0xd800 && c <= 0xdbff && i + 1 < s.length ? 2 : 1;
      n += 1;
    }
    return i;
  }

  // ---------- Blocks ----------

  // The leaf blocks of the part in document order: block elements without nested
  // blocks. Only ids inside `.text` count (the page has other ids).
  let leafCache = null;
  function leaves() {
    // Built again if the text was replaced since (the hub's reader app).
    if (leafCache && leafCache.length > 0 && !leafCache[0].isConnected) {
      leafCache = null;
    }
    leafCache =
      leafCache ||
      Array.from(text.querySelectorAll("[id]")).filter(
        (el) =>
          BLOCK_ID.test(el.id) &&
          !Array.from(el.querySelectorAll("[id]")).some((c) => BLOCK_ID.test(c.id)),
      );
    return leafCache;
  }

  function blockText(el) {
    return el.textContent;
  }

  // The code point offset of a boundary point inside `block`.
  function cpOffsetIn(block, node, offset) {
    const range = document.createRange();
    range.setStart(block, 0);
    range.setEnd(node, offset);
    return cpLength(range.toString());
  }

  // A DOM point for code point `cp` of `block`'s text.
  function domPoint(block, cp) {
    const walker = document.createTreeWalker(block, NodeFilter.SHOW_TEXT);
    let remaining = cp;
    let last = null;
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const len = cpLength(node.data);
      if (remaining <= len) {
        return { node, offset: utf16Index(node.data, remaining) };
      }
      remaining -= len;
      last = node;
    }
    return last ? { node: last, offset: last.data.length } : { node: block, offset: 0 };
  }

  // The anchor of a DOM range: its ends moved into leaf blocks.
  function anchorOf(range) {
    const all = leaves();
    let start = null;
    let end = null;
    for (const leaf of all) {
      const r = document.createRange();
      r.selectNodeContents(leaf);
      if (!start) {
        const cmp = r.comparePoint(range.startContainer, range.startOffset);
        if (cmp === 0) {
          start = { block: leaf, offset: cpOffsetIn(leaf, range.startContainer, range.startOffset) };
        } else if (cmp < 0) {
          start = { block: leaf, offset: 0 };
        }
      }
      const cmpEnd = r.comparePoint(range.endContainer, range.endOffset);
      if (cmpEnd === 0) {
        end = { block: leaf, offset: cpOffsetIn(leaf, range.endContainer, range.endOffset) };
      } else if (cmpEnd > 0) {
        end = { block: leaf, offset: cpLength(blockText(leaf)) };
      }
    }
    if (!start || !end) {
      return null;
    }
    const order = all.indexOf(end.block) - all.indexOf(start.block);
    if (order < 0 || (order === 0 && end.offset <= start.offset)) {
      return null;
    }
    return { start, end };
  }

  // The top of the readable area while focus mode hides the top bar: 4 px below the
  // running head (fixed, so the same whether the bar is shown); a page turn and a place
  // put back align the top of the letters' box with it. The head's fade does not count:
  // it shows only while the text is scrolled (see "Whole lines"). Page numbers count
  // pages of this height. Without `gap`, right below the head.
  function readingTop(gap = true) {
    const head = document.querySelector(".running-head");
    if (!head || getComputedStyle(head).display === "none") {
      return 4;
    }
    return Math.max(head.getBoundingClientRect().bottom, 0) + (gap ? 4 : 0);
  }

  // The top of the readable area: below the top bar, or below the running head while
  // focus mode hides the bar (its box may still be sliding away); without `gap`,
  // right below either (see readingTop), else 4 px below the bar too.
  function topLimit(gap = true) {
    const root = document.documentElement;
    const top = document.querySelector(".topbar");
    if (
      !top ||
      (root.classList.contains("reading-focus") &&
        !root.classList.contains("topbar-peek") &&
        !root.classList.contains("page-fits"))
    ) {
      return readingTop(gap);
    }
    return Math.max(top.getBoundingClientRect().bottom, 0) + (gap ? 4 : 0);
  }

  // The top of the page at rest: like topLimit, but a top bar shown for a moment in
  // focus mode (a tap, the sidebar, the bookmark button) does not count. The reading
  // position and bookmarks are measured from it, as page turns leave the page.
  function pageTop() {
    const root = document.documentElement;
    if (root.classList.contains("reading-focus") && !root.classList.contains("page-fits")) {
      return readingTop();
    }
    return topLimit();
  }

  // The topmost leaf block that is (at least partly) visible below the top bar (or
  // below `limit`, a height in the window).
  function topBlock(limit = topLimit()) {
    const all = leaves();
    // Blocks are in document order, so their bottoms grow: binary search for the
    // first one below the limit.
    let lo = 0;
    let hi = all.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (all[mid].getBoundingClientRect().bottom > limit) {
        hi = mid;
      } else {
        lo = mid + 1;
      }
    }
    // Skip blocks without a box or without text (an empty line, an uncaptioned
    // image): a bookmark or position there could not be found again.
    while (
      lo < all.length &&
      (all[lo].getBoundingClientRect().height === 0 || !all[lo].textContent.trim())
    ) {
      lo += 1;
    }
    return all[lo] || null;
  }

  // ---------- Requests ----------

  async function postJson(url, body, keepalive) {
    const response = await fetch(url, {
      method: "POST",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify(body),
      keepalive: Boolean(keepalive),
    });
    // No profile any more: reloading leads to the profile choice (app.js).
    reloadIfSignedOut(response);
    if (!response.ok) {
      let message = `${response.status}`;
      try {
        message = (await response.json()).error || message;
      } catch (e) {
        // Not JSON.
      }
      throw new Error(message);
    }
    return response.status === 204 ? null : response.json();
  }

  // ---------- Data source ----------

  // Where the reader's data comes from and goes to: the instance's server, or the hub's
  // reader app (assets/hub/hub.js sets `window.shelfgaugeSource`), which keeps it on
  // the device and renders lists, pages and results with the same code (WASM).
  const source = window.shelfgaugeSource || {
    // The page of another part (notes open in a panel from it), as a document.
    async page(url) {
      const r = await fetch(url, { credentials: "same-origin" });
      if (!r.ok) {
        throw new Error(r.statusText);
      }
      return new DOMParser().parseFromString(await r.text(), "text/html");
    },
    // The sidebar's lists (`.annotation-lists`) as HTML.
    async lists() {
      const response = await fetch(createUrl, { headers: { Accept: "text/html" } });
      reloadIfSignedOut(response);
      if (!response.ok) {
        throw new Error(`${createUrl}: ${response.status}`);
      }
      return response.text();
    },
    // A new bookmark (`{block}`) or quote (anchor and `note`).
    create(body) {
      return postJson(createUrl, body);
    },
    // Deletes the annotation of a list's delete form.
    remove(form) {
      return postJson(form.action, {});
    },
    // Replaces the note of a list's note form (blank removes it).
    setNote(form, note) {
      return postJson(form.action, { note });
    },
    // Saves the reading position (`{block}`).
    savePosition(body, keepalive) {
      return postJson(positionUrl, body, keepalive);
    },
    // The Search tab's results (`.find-results`) for the raw query, as HTML.
    async find(raw, signal) {
      const url = `${document.querySelector(".find-form").dataset.href}?q=${encodeURIComponent(raw)}`;
      const response = await fetch(url, { headers: { Accept: "text/html" }, signal });
      reloadIfSignedOut(response);
      if (!response.ok) {
        throw new Error(`${response.status}`);
      }
      return response.text();
    },
  };

  // ---------- Toast ----------

  let toastTimer = null;
  function toast(message) {
    let el = document.querySelector(".reader-toast");
    if (!el) {
      el = document.createElement("div");
      el.className = "reader-toast";
      el.setAttribute("role", "status");
      document.body.append(el);
    }
    el.textContent = message;
    el.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      el.hidden = true;
    }, 2500);
  }

  // ---------- Sidebar tabs and lists ----------

  const sidebar = document.getElementById("sidebar");

  function showTab(name, remember = true) {
    if (!sidebar) {
      return;
    }
    const all = Array.from(sidebar.querySelectorAll(".tab-panel"));
    const panels = all.filter((p) => !p.hidden);
    // An unknown tab, or Contents in a book without them: the first tab there is, and
    // the chosen tab stays remembered for the next book.
    const known = panels.some((p) => p.dataset.tab === name);
    if (!known && panels.length) {
      name = panels[0].dataset.tab;
    }
    for (const panel of all) {
      panel.classList.toggle("active", panel.dataset.tab === name);
    }
    for (const tab of sidebar.querySelectorAll(".reader-tabs a")) {
      const active = tab.dataset.tab === name;
      tab.classList.toggle("active", active);
      tab.setAttribute("aria-current", active ? "true" : "false");
    }
    syncListActions();
    syncPager();
    // The Search tab comes and goes with the query: never remembered.
    if (known && remember && name !== "find") {
      storageSet(TAB_KEY, name);
    }
  }

  async function refreshLists() {
    const lists = sidebar && sidebar.querySelector(".annotation-lists");
    if (!lists || !createUrl) {
      return;
    }
    const html = await source.lists();
    const template = document.createElement("template");
    template.innerHTML = html.trim();
    const replacement = template.content.firstElementChild;
    const active = sidebar.querySelector(".reader-tabs a.active");
    // The items checked before stay checked (those still there).
    const checked = new Set(Array.from(lists.querySelectorAll(".item-select:checked"), (box) => box.closest("li").dataset.id));
    if (replacement) {
      lists.replaceWith(replacement);
      for (const li of replacement.querySelectorAll("li[data-id]")) {
        const box = li.querySelector(":scope > .item-select");
        if (box && checked.has(li.dataset.id)) {
          box.checked = true;
        }
      }
    }
    // The replaced panels lost their state: show the same tab again.
    showTab(active ? active.dataset.tab : storageGet(TAB_KEY) || "toc", false);
    syncPager();
    highlight();
    drawBookmarks();
  }

  // The ‹ › buttons under the book link (at the right of the list actions) page through the open tab (the sidebar scrolls) like
  // Page Up / Page Down; each is disabled at its end.
  let syncPager = () => {};

  function setupPager() {
    const tools = sidebar.querySelector(".sidebar-tools");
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
        // The visible part below the sticky tab row, less a little overlap, like the
        // browser's Page Down.
        const row = pager.closest(".sidebar-head").getBoundingClientRect().height;
        const page = Math.max(sidebar.clientHeight - row - 40, 40);
        sidebar.scrollBy({ top: Number(button.dataset.page) * page, behavior: "smooth" });
      }
    }, { signal });
    sidebar.addEventListener("scroll", syncPager, { passive: true, signal });
    window.addEventListener("resize", syncPager, { signal });
    syncPager();
  }

  // A jump to a bookmark, mark or note does not move the reading position until the
  // reader reads on from there (another part holds it when it opens: `from=mark`).
  function markJump(href) {
    const url = new URL(href, window.location.href);
    if (url.pathname + url.search === here()) {
      settle(false);
      const id = decodeURIComponent(url.hash.slice(1));
      holdAt(BLOCK_ID.test(id) ? document.getElementById(id) : null, 0);
    }
  }

  // ---------- The list actions: selection, copy, export, note, delete ----------

  // The Bookmarks and Quotes tabs have a checkbox on each item; the line in the
  // sidebar head (`.list-actions`, shown while one of them is open and has something
  // in it) acts on the items checked in the open tab: Select all (checked, partly or
  // not), Note (exactly one item: its note form opens in place), Delete (after a
  // confirmation), and on the Quotes tab Copy, with Export and Delete in the menu
  // behind ⋯. With nothing checked, Copy
  // and Export take every quote and note (`.export-text`); one checked quote is copied
  // as one quote for a message (`data-copy`, with the book after it); several are put
  // together like the export (`selectionText`). The texts are in the lists' HTML,
  // made by the server or the hub's WASM module, so both readers give the same text,
  // offline too.
  function activeListPanel() {
    const panel = sidebar.querySelector(".tab-panel.active");
    return panel && (panel.dataset.tab === "bookmarks" || panel.dataset.tab === "marks") ? panel : null;
  }

  function checkedItems(panel = activeListPanel()) {
    return panel ? Array.from(panel.querySelectorAll(".item-select:checked"), (box) => box.closest("li")) : [];
  }

  function named(el, text) {
    el.title = text;
    el.setAttribute("aria-label", text);
  }

  function syncListActions() {
    const actions = sidebar.querySelector(".sidebar-tools .list-actions");
    if (!actions) {
      return;
    }
    const panel = activeListPanel();
    const boxes = panel ? panel.querySelectorAll(".item-select") : [];
    const quotes = !!panel && panel.dataset.tab === "marks";
    const exportable = quotes && !!panel.querySelector(".export-text");
    actions.hidden = !panel || !(boxes.length || exportable);
    if (actions.hidden) {
      return;
    }
    for (const li of panel.querySelectorAll("li")) {
      const box = li.querySelector(":scope > .item-select");
      li.classList.toggle("selected", !!box && box.checked);
    }
    const n = checkedItems(panel).length;
    const all = actions.querySelector(".select-all");
    all.disabled = !boxes.length;
    all.checked = !!boxes.length && n === boxes.length;
    all.indeterminate = n > 0 && n < boxes.length;
    named(all, all.checked ? "Clear the selection" : "Select all");
    const copy = actions.querySelector(".list-copy");
    copy.hidden = !exportable;
    const what = n === 0 ? "all quotes and notes" : n === 1 ? "the selected quote" : `${n} selected quotes`;
    named(copy, `Copy ${what}`);
    const note = actions.querySelector(".list-note");
    note.disabled = n !== 1;
    const one = n === 1 ? checkedItems(panel)[0] : null;
    const summary = one && one.querySelector(".note-edit > summary");
    named(note, summary ? summary.textContent : "Write a note (select one item)");
    // The Quotes tab: Export and Delete in the menu behind ⋯; the Bookmarks tab: Delete
    // on the line (it has no Export).
    const more = actions.querySelector(".list-more");
    more.hidden = !quotes;
    if (!quotes) {
      more.open = false;
    }
    actions.querySelector(":scope > .list-delete").hidden = quotes;
    const exp = more.querySelector(".list-export");
    exp.querySelector(".menu-label").textContent = n === 0 ? "Export all" : n === 1 ? "Export the selected quote" : `Export ${n} selected quotes`;
    exp.hidden = !exportable;
    exp.title = `Export ${what}`;
    const delWhat = n === 0 ? "Delete (select items first)" : `Delete ${n === 1 ? "the selected item" : `${n} selected items`}`;
    for (const del of actions.querySelectorAll(".list-delete")) {
      del.disabled = n === 0;
      named(del, delWhat);
    }
    more.querySelector(".list-delete .menu-label").textContent = n > 1 ? `Delete ${n}` : "Delete";
  }

  // The ⋯ menu (a <details>): a choice in it, Escape or a click elsewhere closes it.
  function setupListMenu() {
    const more = sidebar.querySelector(".sidebar-tools .list-more");
    if (!more) {
      return;
    }
    const summary = more.querySelector("summary");
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && more.open) {
        more.open = false;
        summary.focus();
        event.stopPropagation();
      }
    }, { capture: true, signal });
    document.addEventListener("click", (event) => {
      if (more.open && (!more.contains(event.target) || event.target.closest(".menu button"))) {
        more.open = false;
      }
    }, { signal });
    more.addEventListener("toggle", () => {
      if (more.open) {
        const first = more.querySelector(".menu button:not([hidden]):not(:disabled)");
        if (first) {
          first.focus();
        }
      }
    }, { signal });
  }

  // Several checked quotes put together as `unlinked` in
  // crates/shelfgauge-core/src/annotations/export.rs does: the head, `## Quotes`, a
  // section's heading where it changes, `***` between the records, one line break at
  // the end (the parts are made by `unlinked_head`, `section_heading` and
  // `quote_record` there; a test there checks this assembly).
  function selectionText(items) {
    const area = sidebar.querySelector(".export-text");
    let out = `${(area && area.dataset.head) || ""}## Quotes\n\n`;
    let section;
    items.forEach((li, i) => {
      if (i > 0) {
        out += "***\n\n";
      }
      const heading = li.dataset.section ?? null;
      if (heading !== section) {
        out += heading || "";
        section = heading;
      }
      out += li.dataset.export || "";
    });
    return `${out.trimEnd()}\n`;
  }

  // What Copy and Export take, with the toast's words for Copy.
  function listText() {
    const items = checkedItems();
    if (items.length === 1) {
      return { text: items[0].dataset.copy || "", done: "Quote copied." };
    }
    if (items.length > 1) {
      return { text: selectionText(items), done: `${items.length} quotes copied.` };
    }
    const area = sidebar.querySelector(".export-text");
    return { text: area ? area.value : "", done: "Quotes and notes copied." };
  }

  function counted(n, one) {
    return `${n} ${one}${n === 1 ? "" : "s"}`;
  }

  async function deleteChecked() {
    const items = checkedItems();
    if (!items.length) {
      return;
    }
    const kinds = [
      ["quote", items.filter((li) => li.matches(".mark-item")).length],
      ["bookmark", items.filter((li) => li.matches(".bookmark-item")).length],
      ["note", items.filter((li) => li.matches(".note-item")).length],
    ].filter(([, n]) => n > 0);
    const what = items.length === 1 ? `this ${kinds[0][0]}` : kinds.map(([one, n]) => counted(n, one)).join(" and ");
    if (!confirm(`Delete ${what}?`)) {
      return;
    }
    let failed = 0;
    let error = "";
    for (const li of items) {
      const form = li.querySelector(".delete-form");
      try {
        await source.remove(form);
      } catch (e) {
        failed += 1;
        error = e.message;
      }
    }
    try {
      await refreshLists();
    } catch (e) {
      console.error(e);
    }
    toast(failed ? `Could not delete ${failed} of ${items.length}: ${error}` : "Deleted.");
  }

  function openCheckedNote() {
    const [li] = checkedItems();
    const details = li && li.querySelector(".note-edit");
    if (details) {
      details.open = true;
      li.scrollIntoView({ block: "nearest" });
    }
  }

  // Copies `text`; the clipboard API where the page is a secure context, else a
  // selected textarea and the copy command (the library's reader over plain HTTP on
  // a LAN address). Resolves to whether it worked.
  async function copyText(text) {
    if (navigator.clipboard && window.isSecureContext) {
      try {
        await navigator.clipboard.writeText(text);
        return true;
      } catch (e) {
        // The command below.
      }
    }
    const focused = document.activeElement;
    const area = document.createElement("textarea");
    area.className = "copy-buffer";
    area.value = text;
    area.setAttribute("readonly", "");
    document.body.append(area);
    area.select();
    area.setSelectionRange(0, area.value.length);
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch (e) {
      ok = false;
    }
    area.remove();
    if (focused instanceof HTMLElement) {
      focused.focus({ preventScroll: true });
    }
    return ok;
  }

  async function copyWithToast(text, done) {
    toast((await copyText(text)) ? done : "Cannot copy here.");
  }

  // Export (`text`): on a touch screen the system's share sheet with the file (to Obsidian,
  // Notes, a messenger), elsewhere (or without Web Share for files) a download. The
  // file's type is text/plain, which Web Share takes; its name ends in .md.
  async function exportFile(text) {
    const area = sidebar.querySelector(".export-text");
    if (!area) {
      return;
    }
    const name = area.dataset.file || "quotes.md";
    const file = new File([text], name, { type: "text/plain" });
    const canShare = !!(navigator.canShare && navigator.canShare({ files: [file] }));
    window.sgLog?.("export", coarse.matches ? "touch" : "desktop", canShare ? "can share" : "cannot share");
    if (coarse.matches && canShare) {
      try {
        await navigator.share({ files: [file] });
        return;
      } catch (e) {
        if (e && e.name === "AbortError") {
          return;
        }
        // Not allowed here: the download below (in a debug build's log, which one).
        window.sgLog?.("export share failed", e && e.name);
      }
    }
    const href = URL.createObjectURL(file);
    const a = document.createElement("a");
    a.href = href;
    a.download = name;
    a.hidden = true;
    document.body.append(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(href), 60000);
  }

  function setupSidebar() {
    if (!sidebar) {
      return;
    }
    sidebar.classList.add("tabbed");
    setupListMenu();
    setupPager();
    showTab(storageGet(TAB_KEY) || "toc");
    sidebar.addEventListener("click", (event) => {
      const tab = event.target.closest(".reader-tabs a[data-tab]");
      if (tab) {
        event.preventDefault();
        showTab(tab.dataset.tab);
        return;
      }
      // A click in an item's padding (not on its link, note or form) checks it.
      const padded = event.target.matches(".annotation-links li") ? event.target.querySelector(":scope > .item-select") : null;
      if (padded) {
        padded.checked = !padded.checked;
        syncListActions();
        return;
      }
      if (event.target.closest(".list-export")) {
        exportFile(listText().text);
        return;
      }
      if (event.target.closest(".list-copy")) {
        const { text, done } = listText();
        copyWithToast(text, done);
        return;
      }
      if (event.target.closest(".list-note")) {
        openCheckedNote();
        return;
      }
      if (event.target.closest(".list-delete")) {
        deleteChecked();
        return;
      }
      const mark = event.target.closest("[data-mark-link]");
      if (mark) {
        markJump(mark.href);
      }
    }, { signal });
    sidebar.addEventListener("change", (event) => {
      if (event.target.matches(".select-all")) {
        const panel = activeListPanel();
        for (const box of panel ? panel.querySelectorAll(".item-select") : []) {
          box.checked = event.target.checked;
        }
        syncListActions();
      } else if (event.target.matches(".item-select")) {
        syncListActions();
      }
    }, { signal });
    sidebar.addEventListener("submit", async (event) => {
      const noteForm = event.target.closest(".note-form");
      if (noteForm) {
        event.preventDefault();
        const note = noteForm.elements.note.value;
        if (cpLength(note) > maxNote) {
          toast(`The note is too long; the limit is ${maxNote} characters.`);
          return;
        }
        const save = noteForm.querySelector("[type=submit]");
        save.disabled = true;
        try {
          await source.setNote(noteForm, note);
          await refreshLists();
          toast("Note saved.");
        } catch (e) {
          save.disabled = false;
          toast(`Could not save: ${e.message}`);
        }
        return;
      }
      const form = event.target.closest(".delete-form");
      if (!form) {
        return;
      }
      event.preventDefault();
      try {
        await source.remove(form);
        await refreshLists();
        toast("Deleted.");
      } catch (e) {
        toast(`Could not delete: ${e.message}`);
      }
    }, { signal });
  }

  // ---------- Highlights ----------

  const canHighlight = typeof CSS !== "undefined" && CSS.highlights && typeof Highlight === "function";

  // The flat text of the part (leaf texts joined with "\n") and where each leaf
  // starts in it (UTF-16 units), for finding a quote whose offsets no longer fit.
  function flatText(all) {
    const starts = [];
    let flat = "";
    all.forEach((leaf, i) => {
      if (i > 0) {
        flat += "\n";
      }
      starts.push(flat.length);
      flat += blockText(leaf);
    });
    return { flat, starts };
  }

  function rangeAt(all, flat, starts, from, to) {
    const locate = (pos) => {
      let i = starts.length - 1;
      while (i > 0 && starts[i] > pos) {
        i -= 1;
      }
      const leaf = all[i];
      const local = Math.min(pos - starts[i], blockText(leaf).length);
      return domPoint(leaf, cpLength(blockText(leaf).slice(0, local)));
    };
    const a = locate(from);
    const b = locate(to);
    const range = document.createRange();
    range.setStart(a.node, a.offset);
    range.setEnd(b.node, b.offset);
    return range;
  }

  // The range of a saved mark in this part, re-found by its text if needed.
  function markRange(item, all, flatInfo) {
    const startEl = document.getElementById(item.dataset.startBlock);
    const endEl = document.getElementById(item.dataset.endBlock);
    const quote = item.dataset.text || "";
    if (!quote) {
      return null;
    }
    const { flat, starts } = flatInfo();
    if (startEl && endEl && text.contains(startEl) && text.contains(endEl)) {
      const si = all.indexOf(startEl);
      const ei = all.indexOf(endEl);
      if (si >= 0 && ei >= si) {
        const from = starts[si] + utf16Index(blockText(startEl), Number(item.dataset.startOffset));
        const to = starts[ei] + utf16Index(blockText(endEl), Number(item.dataset.endOffset));
        if (flat.slice(from, to) === quote) {
          return rangeAt(all, flat, starts, from, to);
        }
      }
    }
    // The rendering changed: look for prefix + text + suffix in this part.
    const needle = (item.dataset.prefix || "") + quote + (item.dataset.suffix || "");
    const at = flat.indexOf(needle);
    if (at < 0) {
      return null;
    }
    const from = at + (item.dataset.prefix || "").length;
    return rangeAt(all, flat, starts, from, from + quote.length);
  }

  function clearFallbackMarks() {
    for (const mark of text.querySelectorAll("mark.sg-mark")) {
      mark.replaceWith(...mark.childNodes);
    }
    text.normalize();
  }

  // Without the Custom Highlight API: wrap the text nodes of a range in <mark>
  // (textContent and the offsets stay the same).
  function wrapRange(range, className = "sg-mark") {
    const walker = document.createTreeWalker(range.commonAncestorContainer, NodeFilter.SHOW_TEXT);
    const nodes = [];
    for (let node = walker.currentNode; node; node = walker.nextNode()) {
      if (node.nodeType === Node.TEXT_NODE && range.intersectsNode(node)) {
        nodes.push(node);
      }
    }
    for (let node of nodes) {
      const start = node === range.startContainer ? range.startOffset : 0;
      const end = node === range.endContainer ? range.endOffset : node.data.length;
      if (end <= start) {
        continue;
      }
      if (end < node.data.length) {
        node.splitText(end);
      }
      if (start > 0) {
        node = node.splitText(start);
      }
      const mark = document.createElement("mark");
      mark.className = className;
      node.replaceWith(mark);
      mark.append(node);
    }
  }

  function highlight() {
    const items = sidebar ? Array.from(sidebar.querySelectorAll(".mark-item:not([data-lost])")) : [];
    if (!canHighlight) {
      clearFallbackMarks();
    }
    const all = leaves();
    let cached = null;
    const flatInfo = () => {
      cached = cached || flatText(all);
      return cached;
    };
    const ranges = [];
    for (const item of items) {
      try {
        const range = markRange(item, all, flatInfo);
        if (range) {
          ranges.push(range);
        }
      } catch (e) {
        console.error(e);
      }
    }
    if (canHighlight) {
      CSS.highlights.set("sg-mark", new Highlight(...ranges));
    } else {
      // Wrap from the end so earlier ranges stay valid.
      for (const range of ranges.reverse()) {
        wrapRange(range);
      }
    }
  }

  // ---------- Creating marks ----------

  // On a desktop a selection in the text offers Quote (saved at once) and Note (a form
  // for the note) in a popup below it, shown once the mouse button is up. On a touch
  // screen the selection stays the browser's, with its handles and menu; a bar at the
  // bottom of the screen, in place of the status line, has one button, Quote. It starts
  // the quote mode (`quoting`): the browser's selection, and its menu with it, gives way
  // to a highlight of whole words, a tap on a word moves an end of the quote there, and
  // the bar has Save, Note and ✕. The popup or bar is made once per selection and only
  // updated while it changes. The range is cached on every change: a tap on the bar may
  // collapse the browser's selection before its click.
  //
  // While a selection exists, a quote is made or the form is open, the reader holds
  // still (`selecting()`): no top bar sliding in, no cover of the cut line, no page
  // turns by a tap (in the quote mode a swipe turns pages within the part).

  let popup = null;
  // The latest selection in the text (a copy), and whether the note form is open.
  let held = null;
  let formOpen = false;
  // The quote mode's quote, `{ from, to }` in the part's flat text (flatText), or null.
  let quoting = null;
  // Desktop: a mouse button is down (a selection being dragged).
  let mouseDown = false;
  // Until this time a collapse of the selection is the browser's answer to the click on
  // Cancel in the note form: the selection is put back.
  let keepSelectionUntil = 0;
  // Set by setupCut: the cut cover follows the start and end of a selection.
  let marksChanged = () => {};

  const coarse = window.matchMedia("(pointer: coarse)");

  // The selection's range when it lies in the text and is not collapsed.
  function textSelection() {
    const selection = window.getSelection();
    if (!selection || selection.isCollapsed || selection.rangeCount === 0) {
      return null;
    }
    const range = selection.getRangeAt(0);
    return text.contains(range.commonAncestorContainer) ? range : null;
  }

  // Chrome on a touch screen draws the start handle of a selection that starts at a
  // paragraph's first character under the paragraph's last automatic hyphen instead
  // (a selection starting later in the paragraph is drawn right). While such a
  // selection lasts, that paragraph is not hyphenated automatically: it is laid out
  // again once, its first word staying in place. Its hyphens come back when the
  // selection ends (`hidePopup`), not when the start moves on: a paragraph laid out
  // again under the finger would move the handle. Chromium alone has
  // `navigator.userAgentData`.
  const startHandleBug = coarse.matches && "userAgentData" in navigator;
  const unhyphenated = new Set();

  function keepStartHandle(range) {
    if (!startHandleBug) {
      return;
    }
    const node = range.startContainer;
    const block = (node.nodeType === Node.ELEMENT_NODE ? node : node.parentElement)?.closest("[id]");
    if (!block || !BLOCK_ID.test(block.id) || !text.contains(block) || unhyphenated.has(block)) {
      return;
    }
    const before = document.createRange();
    before.setStart(block, 0);
    before.setEnd(node, range.startOffset);
    if (before.toString().trim() !== "") {
      return;
    }
    block.style.hyphens = "manual";
    unhyphenated.add(block);
    window.sgLog?.("unhyphenated", block.id);
  }

  function rehyphenate() {
    for (const block of unhyphenated) {
      block.style.removeProperty("hyphens");
    }
    unhyphenated.clear();
  }

  // Whether a selection for a quote is being made: the reader holds still.
  function selecting() {
    return formOpen || quoting !== null || textSelection() !== null;
  }

  function clearSelection() {
    const selection = window.getSelection();
    if (selection) {
      selection.removeAllRanges();
    }
  }

  // The selected text shown while the note form is open (the form's focus clears the
  // browser's selection).
  function showPending(range) {
    if (canHighlight) {
      CSS.highlights.set("sg-pending", new Highlight(range));
    } else {
      wrapRange(range, "sg-pending");
    }
  }

  function clearPending() {
    if (canHighlight) {
      CSS.highlights.delete("sg-pending");
      return;
    }
    const marks = text.querySelectorAll("mark.sg-pending");
    for (const mark of marks) {
      mark.replaceWith(...mark.childNodes);
    }
    if (marks.length) {
      text.normalize();
    }
  }

  function hidePopup() {
    if (popup) {
      popup.remove();
      popup = null;
    }
    formOpen = false;
    quoting = null;
    clearPending();
    rehyphenate();
    document.documentElement.classList.remove("marking", "quoting");
    document.documentElement.style.removeProperty("--mark-bar-height");
    marksChanged();
  }

  // Below the selection, inside the viewport; when there is no room below, above it.
  function place(el, rect) {
    const gap = 8;
    const view = window.visualViewport;
    const viewHeight = view ? view.height : window.innerHeight;
    let top = rect.bottom + gap;
    if (top + el.offsetHeight > viewHeight - 8 && rect.top - gap - el.offsetHeight > 8) {
      top = rect.top - gap - el.offsetHeight;
    }
    const left = Math.max(8, Math.min(rect.left, window.innerWidth - el.offsetWidth - 8));
    el.style.top = `${window.scrollY + top}px`;
    el.style.left = `${window.scrollX + left}px`;
  }

  // The bar sits at the bottom of the screen by CSS (`bottom: 0`), which the browser
  // keeps in place while its toolbar slides away during a scroll. Only while the note
  // is typed is it lifted above a phone's keyboard: Chrome shrinks just the visual
  // viewport for it, and a fixed element keeps to the layout viewport. The document gets
  // room for the bar below the text, so the last lines can be scrolled above it.
  function placeBar() {
    if (!popup || !popup.classList.contains("mark-bar")) {
      return;
    }
    const view = window.visualViewport;
    const lift = formOpen && view
      ? Math.max(0, window.innerHeight - (view.offsetTop + view.height))
      : 0;
    if (lift > 0) {
      popup.style.bottom = `${lift}px`;
    } else {
      popup.style.removeProperty("bottom");
    }
    document.documentElement.style.setProperty("--mark-bar-height", `${popup.offsetHeight}px`);
  }

  // A button that keeps the selection: a press on it would collapse it.
  function popupButton(label, title, onClick) {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = label;
    button.title = title;
    for (const type of ["pointerdown", "mousedown"]) {
      button.addEventListener(type, (e) => e.preventDefault(), { signal });
    }
    button.addEventListener("click", onClick, { signal });
    return button;
  }

  function lengthNote(length) {
    return length > maxText
      ? `${length} characters, the limit is ${maxText}`
      : `${length} ${length === 1 ? "character" : "characters"}`;
  }

  // The bar (touch) or the popup (desktop), made once and then updated for the cached
  // selection.
  function showActions() {
    const bar = coarse.matches;
    if (!popup) {
      popup = document.createElement("div");
      popup.className = bar ? "mark-popup mark-bar" : "mark-popup";
      fillActions();
      document.body.append(popup);
    }
    const length = cpLength(held.range.toString());
    const count = popup.querySelector(".mark-count");
    if (count) {
      count.textContent = quoting && oneWord(quoting) ? "Tap the last word" : lengthNote(length);
    }
    // Quote on the bar only starts the quote mode, where a long selection can be cut.
    for (const button of popup.querySelectorAll(".mark-button:not(.mark-start)")) {
      button.disabled = length > maxText;
    }
    if (bar) {
      document.documentElement.classList.add("marking");
      placeBar();
    } else {
      place(popup, held.range.getBoundingClientRect());
    }
  }

  function fillActions() {
    popup.textContent = "";
    popup.classList.remove("form");
    if (popup.classList.contains("mark-bar") && !quoting) {
      const start = popupButton("Quote", "Make a quote of this text", startQuoting);
      start.className = "mark-button mark-start";
      popup.append(start);
      return;
    }
    const quote = popupButton(quoting ? "Save" : "Quote", "Keep this text as a quote", () => saveQuote(null));
    const note = popupButton("Note", "Keep this text as a quote with a note", showNoteForm);
    quote.className = "mark-button mark-quote";
    note.className = "mark-button mark-note";
    if (quoting) {
      const count = document.createElement("span");
      count.className = "mark-count";
      const close = popupButton("✕", "Leave without a quote", () => {
        held = null;
        hidePopup();
      });
      close.className = "mark-close";
      close.setAttribute("aria-label", "Leave without a quote");
      popup.append(count, quote, note, close);
    } else {
      popup.append(quote, note);
    }
  }

  // ---------- The quote mode (touch screens) ----------

  // A word as quotes take it: letters and digits (soft hyphens and joiners inside),
  // joined by hyphens, apostrophes and the point of a number, with the opening
  // punctuation before it and the closing punctuation and the sentence's end after it;
  // no comma, no dash. Text written without spaces goes by what stands between marks.
  const WORD = /[\p{Ps}\p{Pi}"']*[\p{L}\p{M}\p{N}\u00ad\u200c\u200d]+(?:(?:[-\u2010\u2011'’]|[.,](?=\p{N}))[\p{L}\p{M}\p{N}\u00ad\u200c\u200d]+)*[\p{Pe}\p{Pf}"'“.!?…]*/gu;

  // The words of `leaf`, `{ from, to }` in its text.
  function wordsOf(leaf) {
    return Array.from(blockText(leaf).matchAll(WORD), (m) => ({ from: m.index, to: m.index + m[0].length }));
  }

  // Whether `quote` is a single word (nothing tapped yet).
  function oneWord(quote) {
    return !/\s/.test(flatText(leaves()).flat.slice(quote.from, quote.to));
  }

  // Quote on the bar: the browser's selection, widened to whole words, becomes the
  // quote being made.
  function startQuoting() {
    const anchor = held && anchorOf(held.range);
    if (!anchor) {
      return;
    }
    const all = leaves();
    const { starts } = flatText(all);
    const at = (end) => utf16Index(blockText(end.block), end.offset);
    const first = at(anchor.start);
    const last = at(anchor.end);
    const from = wordsOf(anchor.start.block).find((w) => w.to > first)?.from ?? first;
    const to = wordsOf(anchor.end.block).filter((w) => w.from < last).pop()?.to ?? last;
    document.documentElement.classList.add("quoting");
    setQuote({
      from: starts[all.indexOf(anchor.start.block)] + Math.min(from, first),
      to: starts[all.indexOf(anchor.end.block)] + Math.max(to, last),
    });
    clearSelection();
    fillActions();
    showActions();
  }

  // Shows `quote` as the quote being made.
  function setQuote(quote) {
    const all = leaves();
    const range = () => {
      const { flat, starts } = flatText(all);
      return rangeAt(all, flat, starts, quote.from, quote.to);
    };
    quoting = quote;
    clearPending();
    showPending(range());
    // Taken again: without the Custom Highlight API the text nodes were split.
    held = { range: range() };
    marksChanged();
  }

  // A tap in the quote mode: the quote reaches to the word there; a word inside it
  // becomes the end nearer to it.
  function tapWord(x, y) {
    // Nothing in the text can be selected in this mode, and a browser may give no
    // caret in such text: it is asked without the mode's style.
    const root = document.documentElement;
    root.classList.remove("quoting");
    const caret = caretAt(x, y);
    root.classList.add("quoting");
    const all = leaves();
    const index = caret ? all.findIndex((leaf) => leaf.contains(caret.node)) : -1;
    if (index < 0) {
      return;
    }
    const before = document.createRange();
    before.setStart(all[index], 0);
    before.setEnd(caret.node, caret.offset);
    const at = before.toString().length;
    const far = (w) => Math.max(w.from - at, at - w.to, 0);
    const word = wordsOf(all[index]).reduce((best, w) => (best && far(best) <= far(w) ? best : w), null);
    if (!word) {
      return;
    }
    const base = flatText(all).starts[index];
    const from = base + word.from;
    const to = base + word.to;
    const next = { ...quoting };
    if (from < next.from) {
      next.from = from;
    } else if (to > next.to) {
      next.to = to;
    } else if (from - next.from < next.to - to) {
      next.from = from;
    } else {
      next.to = to;
    }
    setQuote(next);
    showActions();
  }

  // Saves the cached selection as a quote with `note` (or none). Errors go to `info`
  // (the form) or a toast.
  async function saveQuote(note, info) {
    const range = held && held.range;
    const anchor = range && anchorOf(range);
    if (!anchor) {
      return false;
    }
    const buttons = popup ? Array.from(popup.querySelectorAll("button")) : [];
    for (const button of buttons) {
      button.disabled = true;
    }
    try {
      await source.create({
        start_block: anchor.start.block.id,
        start_offset: anchor.start.offset,
        end_block: anchor.end.block.id,
        end_offset: anchor.end.offset,
        note: note || "",
      });
    } catch (e) {
      for (const button of buttons) {
        button.disabled = false;
      }
      if (info) {
        info.textContent = `Could not save: ${e.message}`;
      } else {
        toast(`Could not save: ${e.message}`);
      }
      return false;
    }
    held = null;
    clearSelection();
    hidePopup();
    await refreshLists();
    toast("Quote saved.");
    return true;
  }

  // The note form in the popup (or bar), with `message` above the note; `save(note,
  // info)` is called with a note of an allowed length. Returns the note's field.
  function fillNoteForm(message, save) {
    formOpen = true;
    popup.textContent = "";
    popup.classList.add("form");
    const form = document.createElement("form");
    const info = document.createElement("p");
    info.className = "muted";
    info.textContent = message;
    const note = document.createElement("textarea");
    note.rows = 3;
    note.placeholder = "Note";
    note.setAttribute("aria-label", "Note");
    const actions = document.createElement("div");
    actions.className = "actions";
    const saveButton = document.createElement("button");
    saveButton.type = "submit";
    saveButton.textContent = "Save";
    const cancel = document.createElement("button");
    cancel.type = "button";
    cancel.textContent = "Cancel";
    cancel.addEventListener("click", cancelForm, { signal });
    actions.append(saveButton, cancel);
    form.append(info, note, actions);
    popup.append(form);
    form.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        cancelForm();
      } else if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
        form.requestSubmit();
      }
    }, { signal });
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      if (cpLength(note.value) > maxNote) {
        info.textContent = `The note is too long; the limit is ${maxNote} characters.`;
        return;
      }
      save(note.value, info);
    }, { signal });
    return note;
  }

  function showNoteForm() {
    if (!popup || !held) {
      return;
    }
    const range = held.range;
    const length = cpLength(range.toString());
    if (length > maxText) {
      return;
    }
    if (!quoting) {
      showPending(range);
    }
    const note = fillNoteForm(`${lengthNote(length)} selected.`, (value, info) => saveQuote(value, info));
    if (popup.classList.contains("mark-bar")) {
      placeBar();
    } else {
      // The form is taller than the buttons: place it again.
      place(popup, range.getBoundingClientRect());
    }
    note.focus({ preventScroll: true });
  }

  // A note without a quote, on the place a bookmark would go (the first whole line at
  // the top of the screen): the same form, in the bar on a touch screen, below that
  // line on a desktop. The place is taken when the form opens, since a phone's
  // keyboard moves the page; saving it also saves the reading position there.
  function showPlaceNoteForm() {
    if (!createUrl) {
      return;
    }
    const at = placeNow();
    if (!at) {
      toast("There is no place for a note here.");
      return;
    }
    held = null;
    clearSelection();
    hidePopup();
    const bar = coarse.matches;
    popup = document.createElement("div");
    popup.className = bar ? "mark-popup mark-bar" : "mark-popup";
    document.body.append(popup);
    const note = fillNoteForm("A note on the place at the top of the page.", async (value, info) => {
      if (!value.trim()) {
        info.textContent = "Write the note first.";
        return;
      }
      const buttons = Array.from(popup.querySelectorAll("button"));
      for (const button of buttons) {
        button.disabled = true;
      }
      try {
        await source.create({ block: at.block.id, offset: at.offset, note: value, place_note: true });
      } catch (e) {
        for (const button of buttons) {
          button.disabled = false;
        }
        info.textContent = `Could not save: ${e.message}`;
        return;
      }
      hidePopup();
      readHere();
      await refreshLists();
      toast("Note saved.");
    });
    if (bar) {
      document.documentElement.classList.add("marking");
      placeBar();
    } else {
      const top = lineTop(at.block, at.offset);
      const left = at.block.getBoundingClientRect().left;
      place(popup, { top, bottom: top + (parseFloat(getComputedStyle(at.block).lineHeight) || 24), left });
    }
    note.focus({ preventScroll: true });
  }

  // Back to the selection and its buttons (the form's focus cleared the selection).
  // The form goes first: removing the focused note can collapse a selection made
  // before it. A collapse right after (the end of the tap on Cancel) is undone too.
  function cancelForm() {
    formOpen = false;
    if (quoting) {
      fillActions();
      showActions();
      return;
    }
    clearPending();
    if (!held) {
      hidePopup();
      return;
    }
    if (popup && popup.contains(document.activeElement)) {
      document.activeElement.blur();
    }
    fillActions();
    restoreSelection();
    keepSelectionUntil = Date.now() + 400;
    showActions();
  }

  // Puts the cached range back as the selection, if the selection is not in the text.
  function restoreSelection() {
    const selection = window.getSelection();
    if (held && selection && !textSelection()) {
      selection.removeAllRanges();
      selection.addRange(held.range.cloneRange());
    }
  }

  function onSelection() {
    if (formOpen || quoting) {
      return;
    }
    const range = textSelection();
    if (!range && held && Date.now() < keepSelectionUntil) {
      // A collapse that is being undone.
      restoreSelection();
      return;
    }
    if (!range) {
      held = null;
      hidePopup();
      return;
    }
    if (!coarse.matches && mouseDown) {
      // Shown once the mouse button is up.
      if (popup) {
        popup.hidden = true;
      }
      return;
    }
    if (popup) {
      popup.hidden = false;
    }
    if (anchorOf(range)) {
      showActions();
    }
  }

  function setupMarks() {
    if (!createUrl) {
      return;
    }
    let timer = null;
    document.addEventListener("selectionchange", () => {
      const range = textSelection();
      if (quoting) {
        // Its start took the browser's selection away; none comes back meanwhile.
        if (range) {
          clearSelection();
        }
        return;
      }
      if (range) {
        held = { range: range.cloneRange() };
        keepStartHandle(range);
      } else if (held && !formOpen && Date.now() < keepSelectionUntil) {
        restoreSelection();
        return;
      }
      marksChanged();
      clearTimeout(timer);
      timer = setTimeout(onSelection, 250);
    }, { signal });
    document.addEventListener("mousedown", (event) => {
      if (event.button === 0 && !(popup && popup.contains(event.target))) {
        mouseDown = true;
      }
      if (popup && !popup.contains(event.target) && formOpen) {
        held = null;
        hidePopup();
      }
    }, { signal });
    document.addEventListener("mouseup", () => {
      if (mouseDown) {
        mouseDown = false;
        clearTimeout(timer);
        timer = setTimeout(onSelection, 0);
      }
    }, { signal });
    window.visualViewport?.addEventListener("resize", placeBar, { signal });
    window.visualViewport?.addEventListener("scroll", placeBar, { signal });
    window.addEventListener("resize", placeBar, { signal });
  }

  // ---------- Bookmarks ----------

  // A bookmark goes on the place the reading position keeps: the first whole line at
  // the top of the screen. That place is where the reader is, so it is also saved as
  // the reading position (a hold from a bookmark opened before ends).
  async function addBookmark() {
    const place = placeNow();
    if (!place || !createUrl) {
      return;
    }
    try {
      await source.create({ block: place.block.id, offset: place.offset });
      readHere();
      await refreshLists();
      toast("Bookmark saved.");
    } catch (e) {
      toast(`Could not save the bookmark: ${e.message}`);
    }
  }

  function setupBookmarks() {
    const button = document.querySelector(".bookmark-button");
    if (button && createUrl) {
      button.hidden = false;
      button.addEventListener("click", addBookmark, { signal });
    }
    const noteButton = document.querySelector(".note-button");
    if (noteButton && createUrl) {
      noteButton.hidden = false;
      // A press would end a selection or move the focus: the form takes it.
      noteButton.addEventListener("mousedown", (e) => e.preventDefault(), { signal });
      noteButton.addEventListener("click", showPlaceNoteForm, { signal });
    }
    document.addEventListener("keydown", (event) => {
      if (event.ctrlKey || event.metaKey || event.altKey || (event.key !== "b" && event.key !== "w")) {
        return;
      }
      const target = event.target;
      const typing =
        target instanceof HTMLInputElement ||
        target instanceof HTMLTextAreaElement ||
        target instanceof HTMLSelectElement ||
        (target instanceof HTMLElement && target.isContentEditable);
      if (!typing) {
        event.preventDefault();
        if (event.key === "b") {
          addBookmark();
        } else {
          showPlaceNoteForm();
        }
      }
    }, { signal });
  }

  // ---------- Contents ----------

  // The server marks the section the part starts in; while scrolling the mark follows
  // the section of the block at the top of the screen (when scrolled to the end of the
  // page, of the last block, so a short last section can be reached). Block ids grow in document
  // order, like the entries.
  function setupContents() {
    const entries = [];
    for (const link of document.querySelectorAll(".toc a")) {
      const id = decodeURIComponent(new URL(link.href).hash.slice(1));
      if (BLOCK_ID.test(id)) {
        entries.push({ link, n: Number(id.slice(1)) });
      }
    }
    if (!entries.length) {
      return;
    }
    let frame = 0;
    const update = () => {
      frame = 0;
      const atEnd =
        window.scrollY > 0 &&
        window.scrollY + window.innerHeight >= document.documentElement.scrollHeight - 2;
      const all = leaves();
      const block = atEnd ? all[all.length - 1] : topBlock();
      if (!block) {
        return;
      }
      const n = Number(block.id.slice(1));
      let current = null;
      for (const entry of entries) {
        if (entry.n > n) {
          break;
        }
        current = entry.link;
      }
      for (const { link } of entries) {
        link.classList.toggle("active", link === current);
      }
    };
    const schedule = () => {
      if (!frame) {
        frame = requestAnimationFrame(update);
      }
    };
    window.addEventListener("scroll", schedule, { passive: true, signal });
    window.addEventListener("resize", schedule, { signal });
    update();
  }

  // ---------- Reading position ----------

  // The place saved is the top line of the screen: its block and the code point offset
  // of the line's first character in the block (0 when the block starts on the
  // screen), so it does not depend on the font, the size or the width.
  //
  // When it is saved:
  // - reading on (page turns, scrolling on by less than JUMP_SCREENS screens at once,
  //   the next or the previous part) counts at once: the place goes out SCROLL_IDLE_MS
  //   after the reader stops, and at once when the page is hidden or left;
  // - after a jump (the contents, the track, a link, a long scroll, a page opened at a
  //   place) only once the reader has stayed DWELL_MS, so a glance elsewhere does not
  //   move the position;
  // - a page opened from a bookmark, a quote or a search result (`from=mark`,
  //   `hit=`), or a jump to a bookmark or quote within the part, holds the position
  //   until the reader has read on a page past that place; so does a page loaded again
  //   at the place it showed (`shownPlace`) when that is not the saved one;
  // - never inside notes, never while "Back to text" waits (`leftReturn`), and never
  //   the place already saved (the page opens at the saved place: just opening a book
  //   on one device does not overwrite a newer position from another one).
  const JUMP_SCREENS = 2;
  // A page past the held place releases it (a share of the screen's height).
  const HOLD_RELEASE = 0.75;
  // Leaving through a link waits this long at most for the position to be saved.
  const LEAVE_WAIT_MS = 800;
  // Set before going to the next or the previous part: that page view continues the
  // reading.
  const SEQUENTIAL_KEY = "shelfgauge-sequential";
  const opened = new URLSearchParams(window.location.search);
  // Saving is off for good in this page view (leaving by "Back to text").
  let suspended = false;
  // The held place: `{ block, offset }`, or `{ y }` (a document height), or null.
  let hold = null;
  // When the last jump happened (0: none).
  let jumpAt = 0;
  // The window's scroll height at the last scroll event.
  let lastY = 0;
  // The saved place (`b<n>:<offset>`), or null.
  let saved = null;
  // The place the page was put at (`{ place, y }`): while the window stays there, it
  // is the place (the top line found there may start a few characters earlier).
  let restored = null;
  // The place at the last scroll, for a change of the width (a turned phone).
  let lastPlace = null;
  let timer = null;

  // The next or the previous part is opened: it continues the reading.
  function markSequential(href) {
    const url = new URL(href, window.location.href);
    storageSet(SEQUENTIAL_KEY, url.pathname + url.search);
  }

  function suspendPosition() {
    suspended = true;
    clearTimeout(timer);
  }

  // Holds the position at the line with code point `offset` of `block` (the window's
  // top without a block) until the reader has read on past it.
  function holdAt(block, offset) {
    hold = block ? { block, offset } : { y: window.scrollY + pageTop() };
  }

  // The window's height of the line with code point `offset` of `block`.
  function lineTop(block, offset) {
    if (offset > 0) {
      const point = domPoint(block, offset);
      const range = document.createRange();
      range.setStart(point.node, point.offset);
      range.setEnd(point.node, Math.min(point.offset + 1, point.node.nodeType === Node.TEXT_NODE ? point.node.data.length : 0));
      const box = Array.from(range.getClientRects()).find((r) => r.height > 0);
      if (box) {
        return box.top;
      }
    }
    return block.getBoundingClientRect().top;
  }

  function holdPassed() {
    const top = hold.block ? lineTop(hold.block, hold.offset) + window.scrollY : hold.y;
    return window.scrollY + pageTop() - top >= HOLD_RELEASE * window.innerHeight;
  }

  // The reader is reading here (a bookmark made): no hold, no dwell, saved now.
  function readHere() {
    hold = null;
    jumpAt = 0;
    settle(false);
  }

  function placeKey(place) {
    return `${place.block.id}:${place.offset}`;
  }

  // The top of character `k` of text node `node` in the window, or null when it has
  // no box (collapsed white space).
  function charTop(node, k) {
    const range = document.createRange();
    range.setStart(node, k);
    range.setEnd(node, Math.min(k + 1, node.data.length));
    const box = Array.from(range.getClientRects()).find((r) => r.height > 0);
    return box ? box.top : null;
  }

  // The code point offset in `block` of the first character on the text line whose
  // top is `top` (or below it), 0 without one. Found from the characters' boxes, not
  // by a probe at a point: a top bar shown over the text must not hide the line.
  function lineStart(block, top) {
    const walker = document.createTreeWalker(block, NodeFilter.SHOW_TEXT);
    let cp = 0;
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const len = node.data.length;
      let last = null;
      for (let k = len - 1; k >= 0 && last === null; k--) {
        last = charTop(node, k);
      }
      if (last === null || last < top - LINE_SLOP) {
        cp += cpLength(node.data);
        continue;
      }
      // Character tops grow along the text: the first one on the line or below it.
      let lo = 0;
      let hi = len - 1;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        let k = mid;
        let t = charTop(node, k);
        while (t === null && k < hi) {
          k += 1;
          t = charTop(node, k);
        }
        if (t === null || t >= top - LINE_SLOP) {
          hi = mid;
        } else {
          lo = k + 1;
        }
      }
      // Not inside a surrogate pair.
      const c = node.data.charCodeAt(lo);
      if (lo > 0 && c >= 0xdc00 && c <= 0xdfff) {
        lo -= 1;
      }
      return cp + cpLength(node.data.slice(0, lo));
    }
    return 0;
  }

  // The reading place now: the first whole text line at the top (a line cut by the top
  // edge has been read on the page before), as `{ block, offset }`, or null.
  function placeNow() {
    if (restored && Math.abs(window.scrollY - restored.y) < 2 && restored.place.block.isConnected) {
      return restored.place;
    }
    let limit = pageTop();
    const cut = lineAt(limit + LINE_SLOP + 1);
    if (cut && cut.top < limit - LINE_SLOP) {
      limit = cut.bottom + 1;
    }
    const block = topBlock(limit);
    if (!block) {
      return null;
    }
    let offset = 0;
    if (block.getBoundingClientRect().top < limit - LINE_SLOP) {
      const line = lineAt(limit + LINE_SLOP + 1);
      offset = line ? lineStart(block, line.top) : 0;
    }
    return { block, offset };
  }

  // Puts the line with code point `offset` of `block` at the top of the reading area.
  function scrollToPlace(block, offset) {
    window.scrollBy({ top: lineTop(block, offset) - pageTop(), behavior: "instant" });
    restored = { place: { block, offset }, y: window.scrollY };
    lastPlace = restored.place;
  }

  // Keeps the place shown in the history entry (`sgReading`). A phone may drop a hidden
  // page (the screen off, the browser minimized) and load its address again, which
  // still names the place the page was opened at.
  function noteShown() {
    const place = placeNow();
    if (place) {
      const sgReading = { block: place.block.id, offset: place.offset };
      history.replaceState(Object.assign({}, history.state, { sgReading }), "");
    }
  }

  // The place `noteShown` left in this history entry, `{ block, offset }`, or null.
  function shownPlace() {
    const kept = history.state && history.state.sgReading;
    const block = kept && !placed && BLOCK_ID.test(kept.block) && document.getElementById(kept.block);
    return block ? { block, offset: Number.isInteger(kept.offset) && kept.offset > 0 ? kept.offset : 0 } : null;
  }

  // Saves the place now if it may be; `leaving`: the page is hidden or left (sent
  // with `keepalive`, no later try). The promise of the save, or null. Leaving
  // without a new place to save tells the source (`leaving`, the hub's reader: a
  // place saved before and not yet sent goes now).
  function settle(leaving) {
    if (!leaving) {
      noteShown();
    }
    const saving = settlePlace(leaving);
    if (leaving && !saving && source.leaving) {
      source.leaving();
    }
    return saving;
  }

  function settlePlace(leaving) {
    clearTimeout(timer);
    if (suspended || !positionUrl) {
      return null;
    }
    if (hold && !holdPassed()) {
      return null;
    }
    hold = null;
    const wait = DWELL_MS - (Date.now() - jumpAt);
    if (wait > 0) {
      if (!leaving) {
        timer = setTimeout(() => settle(false), wait);
      }
      return null;
    }
    const place = placeNow();
    // Never a position inside notes. While "Back to text" is shown, the position
    // stays where the reader came from; a place past the link's target means the
    // reader has stayed here: no way back.
    if (!place || place.block.closest(".notes") || !leftReturn(place.block)) {
      return null;
    }
    const key = placeKey(place);
    if (key === saved) {
      return null;
    }
    saved = key;
    return Promise.resolve(
      source.savePosition({ block: place.block.id, offset: place.offset }, leaving),
    ).catch((e) => {
      console.error(e);
      // Not saved: tried again at the next stop, or as the page is left.
      if (saved === key) {
        saved = null;
      }
    });
  }

  // The place in the URL (`?o=` of a "Continue reading" link, with the block as the
  // fragment), and `o` leaves the URL. The window goes to that line when it is given,
  // or when the fragment is the saved place (as the browser puts a fragment, the top
  // line found there could differ from it and be saved again). The offset the window
  // was put at, or null (a fragment left to the browser, or none).
  function restoreOffset() {
    const offset = Number(opened.get("o"));
    const id = decodeURIComponent(window.location.hash.slice(1));
    const block = BLOCK_ID.test(id) && document.getElementById(id);
    if (opened.has("o")) {
      const params = new URLSearchParams(window.location.search);
      params.delete("o");
      const search = params.toString();
      history.replaceState(history.state, "", `${window.location.pathname}${search ? `?${search}` : ""}${window.location.hash}`);
    }
    if (!block) {
      return null;
    }
    if (Number.isInteger(offset) && offset > 0) {
      scrollToPlace(block, offset);
      return offset;
    }
    if (positionUrl && article.dataset.savedPosition === `${id}:0`) {
      scrollToPlace(block, 0);
      return 0;
    }
    return null;
  }

  function setupPosition() {
    let offset = restoreOffset();
    const kept = shownPlace();
    if (kept) {
      offset = kept.offset;
      scrollToPlace(kept.block, offset);
    }
    setupRescroll(offset, kept && kept.block);
    // Going on to the next or the previous part.
    document.addEventListener("click", (event) => {
      const link = event.target.closest(".reader-nav a[rel='next'], .reader-nav a[rel='prev']");
      if (link) {
        markSequential(link.href);
      }
    }, { signal });
    if (!positionUrl) {
      return;
    }
    saved = article.dataset.savedPosition || null;
    const sequential = storageGet(SEQUENTIAL_KEY) === here() || window.location.hash === "#end";
    storageSet(SEQUENTIAL_KEY, "");
    // Opened at the saved place (Continue reading, the hub's Bookshelf): reading on
    // from there counts at once, as after a page turn.
    const atSaved = restored && placeKey(restored.place) === saved;
    jumpAt = sequential || atSaved ? 0 : Date.now();
    if (kept) {
      if (!atSaved) {
        holdAt(kept.block, kept.offset);
      }
    } else if (opened.get("from") === "mark" || opened.has("hit")) {
      const id = decodeURIComponent(window.location.hash.slice(1));
      holdAt(BLOCK_ID.test(id) ? document.getElementById(id) : null, offset || 0);
    }
    lastY = window.scrollY;
    lastPlace = placeNow();
    // The place kept over a change of the width (set while it settles).
    let resizePlace = null;
    timer = setTimeout(() => settle(false), sequential ? SCROLL_IDLE_MS : DWELL_MS);
    let frame = 0;
    window.addEventListener(
      "scroll",
      () => {
        const y = window.scrollY;
        // A page turn is reading on, however far it goes (`#end`: the end of the part).
        if (
          Math.abs(y - lastY) > JUMP_SCREENS * window.innerHeight &&
          Date.now() >= pageTurnUntil &&
          Date.now() >= layoutScrollUntil
        ) {
          jumpAt = Date.now();
        }
        lastY = y;
        if (!frame) {
          frame = requestAnimationFrame(() => {
            frame = 0;
            if (!resizePlace) {
              lastPlace = placeNow();
            }
          });
        }
        if (!suspended) {
          clearTimeout(timer);
          timer = setTimeout(() => settle(false), SCROLL_IDLE_MS);
        }
      },
      { passive: true, signal },
    );
    // A turned phone or a narrower window: the same line stays at the top (browsers
    // keep the place on their own only roughly, some not at all). Put again after
    // the layout has settled: a turned phone may leave the phone-sized screen, and
    // the top bar slides in or out (a transition), which moves the top of the
    // reading area. Not once the reader scrolls on their own.
    let width = window.innerWidth;
    let resizeTimers = [];
    let resizeMoved = false;
    for (const type of ["wheel", "touchstart", "keydown", "mousedown"]) {
      window.addEventListener(type, () => {
        resizeMoved = true;
      }, { passive: true, signal });
    }
    window.addEventListener("resize", () => {
      if (window.innerWidth === width) {
        return; // A browser toolbar shown or hidden.
      }
      width = window.innerWidth;
      // The reflow's own scroll is no jump.
      layoutScrollUntil = Date.now() + 1500;
      resizePlace = resizePlace || lastPlace;
      resizeMoved = false;
      resizeTimers.forEach(clearTimeout);
      resizeTimers = [100, 450, 900].map((delay, i, all) => setTimeout(() => {
        const place = resizePlace;
        if (i === all.length - 1) {
          resizePlace = null;
        }
        if (place && place.block.isConnected && !resizeMoved) {
          layoutScrollUntil = Date.now() + 400;
          scrollToPlace(place.block, place.offset);
        }
      }, delay));
    }, { signal });
    // Leaving through a link (to the book card, the library, the shelf): the place
    // is saved first, so the page that opens shows it.
    document.addEventListener("click", (event) => {
      const a = event.target.closest("a[href]");
      if (
        event.defaultPrevented ||
        !a ||
        event.button !== 0 ||
        event.ctrlKey ||
        event.metaKey ||
        event.shiftKey ||
        event.altKey ||
        (a.target && a.target !== "_self") ||
        a.hasAttribute("download")
      ) {
        return;
      }
      const url = new URL(a.href, window.location.href);
      if (url.origin !== window.location.origin || url.pathname + url.search === here()) {
        return;
      }
      const saving = settle(true);
      if (saving) {
        event.preventDefault();
        Promise.race([saving, new Promise((resolve) => window.setTimeout(resolve, LEAVE_WAIT_MS))]).then(() => {
          // Pressed again meanwhile: the part is shown already (or another one is).
          if (signal.aborted) {
            return;
          }
          go(a.href, { sequential: a.matches(".reader-nav a[rel='next'], .reader-nav a[rel='prev']") });
        });
      }
    }, { signal });
    const leave = () => settle(true);
    // Another part shown in this page: as when the page is left.
    onAbort(leave);
    let going = false;
    window.addEventListener("pagehide", () => {
      going = true;
      leave();
    }, { signal });
    window.addEventListener("pageshow", () => {
      going = false;
    }, { signal });
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") {
        // Not after `pagehide`: the history may be at the next page already.
        if (!going) {
          noteShown();
        }
        leave();
      }
    }, { signal });
  }

  // Late images or fonts above the target block shift the layout: scroll to the block
  // (to the line at `offset` in it, unless null) again unless the reader has scrolled
  // meanwhile. `block`: that block, else the address's.
  function setupRescroll(offset, block) {
    const id = decodeURIComponent(window.location.hash.slice(1));
    const target = block || BLOCK_ID.test(id) && document.getElementById(id);
    if (!target || placed) {
      return;
    }
    let moved = false;
    const stop = () => {
      moved = true;
    };
    for (const type of ["wheel", "touchstart", "keydown", "mousedown"]) {
      window.addEventListener(type, stop, { once: true, passive: true, signal });
    }
    const again = () => {
      if (moved) {
        return;
      }
      if (offset !== null) {
        layoutScrollUntil = Date.now() + 400;
        scrollToPlace(target, offset);
      } else {
        target.scrollIntoView();
      }
    };
    // The browser may put the fragment again as the page completes.
    window.addEventListener("load", again, { once: true, signal });
    for (const img of text.querySelectorAll("img")) {
      if (!img.complete) {
        img.addEventListener("load", again, { signal });
      }
    }
    // A bundled reading font arrives after the first layout (`font-display: swap`).
    document.fonts?.addEventListener("loadingdone", again, { signal });
  }

  // ---------- Reading fonts ----------

  // How long a font change waits for its font; offline (no copy kept) it applies anyway
  // with the fallback.
  const FONT_WAIT_MS = 3000;

  // The bundled font (reader.css: family names `sg-…`) first in a `font-family`, or null.
  function bundledFamily(fontFamily) {
    const first = fontFamily.split(",")[0].trim().replace(/^["']|["']$/g, "");
    return first.startsWith("sg-") ? first : null;
  }

  // Loads the four faces of a bundled font (`family`): the regular one is awaited (up to
  // FONT_WAIT_MS), the others come along, so the hub reader keeps them all offline
  // (a face is fetched only when drawn otherwise). Resolves at once for a system font.
  function loadFont(family) {
    if (!family || !document.fonts) {
      return Promise.resolve();
    }
    for (const face of ["italic 400", "700", "italic 700"]) {
      document.fonts.load(`${face} 1em "${family}"`).catch(() => {});
    }
    return Promise.race([
      document.fonts.load(`400 1em "${family}"`).catch(() => {}),
      new Promise((resolve) => setTimeout(resolve, FONT_WAIT_MS)),
    ]);
  }

  // ---------- Page turns on touch screens ----------

  // A tap on the right 30 % of the text turns a page forward, on the left 30 % back,
  // in the middle it shows or hides the top bar (focus mode); a swipe to the left turns
  // forward, to the right back. Scrolling stays as it is. A page ends at the start of
  // the line cut by the bottom edge (or of the last line), which opens the next page,
  // so no line is cut at the top and the last line stays in view; that line is lit up
  // briefly. A turn back goes to exactly the page a turn forward came from (the
  // pages turned are remembered), else to the page a turn forward would come from (the
  // line at the top now cut by its bottom edge); it lights no line. The page left is frozen and slides off like a shutter over the new one, to
  // the left forward, to the right back (a view transition of 350 ms, reader.css);
  // the running head and the status line stay. A swipe leads it with the finger
  // (dragShutter): let go past a third of the width or thrown, the page turns, else it
  // comes back. The reader settings' Page turn: Fade lets the text slide a little and
  // fade out and back in the direction of the turn (80 + 120 ms, slide), Off turns at
  // once; with either a swipe turns on letting go. Without view transitions the
  // shutter is that fade too; nothing with reduced motion. At the end of a part the next part opens, at its start the
  // previous one at its end (`#end`). Not on links and controls, with a selection (a tap
  // does nothing then, see Creating marks), an open note or panel (the tap closes it),
  // or in a table that scrolls sideways;
  // swipes not from the screen edges (the system's back gesture). A tap that misses a
  // link in the text (a note reference is a tiny target) by a little opens the link.
  const SWIPE_MIN = 60;
  const SWIPE_MS = 600;
  const TAP_SLOP = 10;
  const TAP_MS = 300;
  const TAP_ZONE = 0.3;
  const LINK_REACH = 24;
  const EDGE = 24;
  // A swipe leads the shutter once the finger went this far sideways; its speed at the
  // release is taken over this last time.
  const DRAG_SLOP = 10;
  const DRAG_SPEED_MS = 100;
  const TURN_SHIFT = 24;
  const TURN_OUT_MS = 80;
  const TURN_IN_MS = 120;
  const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)");
  // The shutter (or the slide): not with reduced motion, nor with the Page turn
  // setting Off (`data-rturn`).
  function animatedTurns() {
    return !reducedMotion.matches && document.documentElement.dataset.rturn !== "off";
  }
  // The shutter itself: animated turns, not the Page turn setting Fade, with view
  // transitions.
  function shutterTurns() {
    return animatedTurns()
      && document.documentElement.dataset.rturn !== "fade"
      && typeof document.startViewTransition === "function";
  }
  // Set by setupSettings: the top bar in focus mode.
  let toggleBar = () => {};
  let hideBar = () => {};
  // The scroll of a turn still sliding out (run at once by the next turn).
  let pendingTurn = null;
  // The view transition of a turn under way (skipped by the next turn), or null.
  let turnTransition = null;
  // Until this time a new selection is the browser's answer to quick taps, not the
  // reader's: it is dropped.
  let tapSelectionUntil = 0;

  // The bottom of the readable area: above the status line. While a browser's toolbar
  // slides, the status line may still be laid out below the screen (taller layout
  // viewport): the visible height less its height is the edge then.
  function bottomLimit() {
    const view = window.visualViewport;
    let bottom = view ? view.height : window.innerHeight;
    const status = document.querySelector(".status-line");
    if (status && getComputedStyle(status).display !== "none") {
      const rect = status.getBoundingClientRect();
      bottom = Math.min(bottom, rect.top, bottom - rect.height);
    }
    return bottom;
  }

  function partLink(rel) {
    return article.querySelector(`.reader-nav a[rel="${rel}"]`);
  }

  // The box of the text line at height `y` of the window (within LINE_SLOP), or null
  // between paragraphs, in an image or a table, or where there is no text. Found from
  // the boxes of the text itself across the whole width of the column, not from one
  // probe point: a probe in the middle misses a short line (a line of dialogue, the
  // end of a paragraph), a space at a line break or whitespace between inline
  // elements. Where no leaf block reaches `y`, the caret at the middle decides.
  const LINE_SLOP = 2;
  function lineAt(y) {
    const all = leaves();
    // Blocks are in document order, so their bottoms grow: the first one reaching y.
    let lo = 0;
    let hi = all.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (all[mid].getBoundingClientRect().bottom >= y - LINE_SLOP) {
        hi = mid;
      } else {
        lo = mid + 1;
      }
    }
    const rects = [];
    let reached = false;
    const range = document.createRange();
    for (let i = lo; i < all.length; i++) {
      const leaf = all[i];
      const box = leaf.getBoundingClientRect();
      if (box.top > y + LINE_SLOP) {
        break;
      }
      if (box.height === 0 || box.bottom < y - LINE_SLOP) {
        continue;
      }
      reached = true;
      if (leaf.closest("table")) {
        return null;
      }
      for (const media of leaf.querySelectorAll("img, svg, video, picture, object, iframe")) {
        const r = media.getBoundingClientRect();
        if (r.height > 0 && r.top < y && r.bottom > y) {
          return null;
        }
      }
      const walker = document.createTreeWalker(leaf, NodeFilter.SHOW_TEXT);
      for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        if (!node.data.trim()) {
          continue;
        }
        range.selectNodeContents(node);
        for (const r of range.getClientRects()) {
          // Collapsed whitespace and the space at a line break have no width.
          if (r.width > 0 && r.height > 0 && r.top - LINE_SLOP <= y && r.bottom + LINE_SLOP >= y) {
            rects.push(r);
          }
        }
      }
    }
    if (!reached) {
      return caretLineAt(y);
    }
    if (rects.length === 0) {
      return null;
    }
    // With tight line spacing the boxes of two lines may both be near y: the line that
    // contains y wins, then the nearest one.
    const distance = (r) =>
      (r.top <= y && r.bottom >= y ? 0 : 1000) + Math.abs((r.top + r.bottom) / 2 - y);
    let best = rects[0];
    for (const r of rects) {
      if (distance(r) < distance(best)) {
        best = r;
      }
    }
    // The other boxes of that line (inline elements, another font, a superscript):
    // those overlapping it by more than half of the smaller height.
    let top = best.top;
    let bottom = best.bottom;
    for (const r of rects) {
      const overlap = Math.min(r.bottom, best.bottom) - Math.max(r.top, best.top);
      if (overlap > Math.min(r.height, best.height) / 2) {
        top = Math.min(top, r.top);
        bottom = Math.max(bottom, r.bottom);
      }
    }
    return { top, bottom };
  }

  // The caret nearest to a point of the window, `{ node, offset }` in a text node of the
  // text, or null.
  function caretAt(x, y) {
    let node = null;
    let offset = 0;
    if (document.caretPositionFromPoint) {
      const position = document.caretPositionFromPoint(x, y);
      node = position && position.offsetNode;
      offset = position ? position.offset : 0;
    } else if (document.caretRangeFromPoint) {
      const caret = document.caretRangeFromPoint(x, y);
      node = caret && caret.startContainer;
      offset = caret ? caret.startOffset : 0;
    }
    return node && node.nodeType === Node.TEXT_NODE && text.contains(node) ? { node, offset } : null;
  }

  // The box of the text line at height `y` from the caret at the middle of the text
  // column, or null between paragraphs, in an image or without the caret APIs.
  function caretLineAt(y) {
    const rect = text.getBoundingClientRect();
    const caret = caretAt(rect.left + rect.width / 2, y);
    if (!caret) {
      return null;
    }
    const { node, offset } = caret;
    const range = document.createRange();
    const length = node.textContent.length;
    // The character at the caret, or the one before it at the end of the node.
    const start = Math.min(offset, Math.max(length - 1, 0));
    range.setStart(node, start);
    range.setEnd(node, Math.min(start + 1, length));
    const box = Array.from(range.getClientRects()).find(
      (r) => r.height > 0 && r.top - LINE_SLOP <= y && r.bottom + LINE_SLOP >= y,
    );
    return box ? { top: box.top, bottom: box.bottom } : null;
  }

  // The nearest text line past height `y` of the window in direction `dir` (1 down,
  // -1 up) within `reach`, when only the space between lines or paragraphs lies
  // between: null across an image or a table, which a turn must not skip.
  const OBJECTS = "img, svg, video, picture, object, iframe, table";
  function lineBeyond(y, dir, reach) {
    const lo = Math.min(y, y + dir * reach);
    const hi = Math.max(y, y + dir * reach);
    const objects = [];
    for (const el of text.querySelectorAll(OBJECTS)) {
      const r = el.getBoundingClientRect();
      if (r.height > 0 && r.bottom > lo && r.top < hi) {
        objects.push(r);
      }
    }
    // Steps of twice the slop: lineAt finds a line within the slop on either side.
    for (let d = 2 * LINE_SLOP; d <= reach; d += 2 * LINE_SLOP) {
      const at = y + dir * d;
      if (objects.some((r) => r.top - LINE_SLOP <= at && r.bottom + LINE_SLOP >= at)) {
        return null;
      }
      const line = lineAt(at);
      if (line) {
        return line;
      }
    }
    return null;
  }

  function flushTurn() {
    if (pendingTurn) {
      const turn = pendingTurn;
      pendingTurn = null;
      turn();
    }
    if (turnTransition) {
      const turn = turnTransition;
      turnTransition = null;
      turn.settle();
      turn.transition.skipTransition();
      endShutter();
    }
    for (const animation of text.getAnimations()) {
      animation.cancel();
    }
  }

  // How long the kept line stays lit after a page turn, and how much of that it stays
  // fully lit before it fades. On the last page of a part the turn moves less than a
  // page and the line is somewhere down the page, not at the top: it stays lit there
  // until the reader's next action (a touch, the wheel, a key, a press of the mouse),
  // then fades in TURN_LINE_OUT_MS; a change of the width (a reflow) puts it out at
  // once. A tab left and come back to keeps it. The reader settings' Line highlight
  // (`data-rhighlight`) sets how long a line is lit: 1 s (the default, TURN_LINE_MS),
  // 2 s or 4 s, all the longer of it fully lit, the fade always TURN_LINE_FADE_MS;
  // Off lights no line, but the kept line of the last page, lit until the next action.
  const TURN_LINE_MS = 1200;
  const TURN_LINE_FADE_MS = 720;
  const TURN_LINE_OUT_MS = 250;

  // How long a line is lit, in milliseconds (0 for none).
  function lineLitMs() {
    const value = document.documentElement.dataset.rhighlight;
    if (value === "off") {
      return 0;
    }
    const seconds = Number(value);
    return seconds > 1 ? seconds * 1000 : TURN_LINE_MS;
  }
  // The listeners of a band kept lit, stopped when it goes.
  let turnLineStay = null;

  // Lights up the band from `top` to `bottom` of the document (not the window) over
  // the text column: it stays on its line wherever the scroll ends. `stay` for the
  // last page of a part. A band still lit from the turn before goes out.
  function lightLine(top, bottom, stay) {
    turnLineStay?.abort();
    turnLineStay = null;
    for (const old of document.querySelectorAll(".turn-line")) {
      old.remove();
    }
    const duration = lineLitMs();
    if (!stay && duration === 0) {
      return;
    }
    const rect = text.getBoundingClientRect();
    const mark = document.createElement("div");
    mark.className = "turn-line";
    mark.setAttribute("aria-hidden", "true");
    // CSSOM, not a style attribute: allowed by the CSP.
    mark.style.top = `${top}px`;
    mark.style.left = `${rect.left + window.scrollX}px`;
    mark.style.width = `${rect.width}px`;
    mark.style.height = `${Math.max(bottom - top, 0)}px`;
    document.body.append(mark);
    if (stay) {
      keepLit(mark);
      return;
    }
    const hold = 1 - TURN_LINE_FADE_MS / duration;
    const fade = mark.animate([{ opacity: 1 }, { opacity: 1, offset: hold }, { opacity: 0 }], {
      duration,
      easing: "ease-in",
    });
    fade.addEventListener("finish", () => mark.remove(), { signal });
    fade.addEventListener("cancel", () => mark.remove(), { signal });
  }

  // Keeps `mark` lit until the reader's next action (see TURN_LINE_OUT_MS).
  function keepLit(mark) {
    const stay = new AbortController();
    turnLineStay = stay;
    const stop = () => {
      stay.abort();
      if (turnLineStay === stay) {
        turnLineStay = null;
      }
    };
    signal.addEventListener("abort", stop, { signal: stay.signal });
    const out = () => {
      stop();
      const fade = mark.animate([{ opacity: 1 }, { opacity: 0 }], {
        duration: TURN_LINE_OUT_MS,
        easing: "ease-in",
      });
      fade.addEventListener("finish", () => mark.remove(), { signal });
      fade.addEventListener("cancel", () => mark.remove(), { signal });
    };
    for (const type of ["touchstart", "wheel", "keydown", "mousedown"]) {
      window.addEventListener(type, out, { capture: true, passive: true, signal: stay.signal });
    }
    // Another width reflows the text: the band would light another line. Not for
    // another height only (a browser toolbar sliding in or out).
    const width = window.innerWidth;
    window.addEventListener("resize", () => {
      if (window.innerWidth !== width) {
        stop();
        mark.remove();
      }
    }, { signal: stay.signal });
  }

  // Whether a turn in this direction leaves the part (or the book): the text ends
  // above the bottom edge (starts below the top edge).
  function atPartEdge(forward) {
    const rect = text.getBoundingClientRect();
    return forward ? rect.bottom <= bottomLimit() + 2 : rect.top >= topLimit() - 2;
  }

  function turnPage(forward) {
    flushTurn();
    hideBar();
    if (atPartEdge(forward)) {
      if (quoting) {
        toast("A quote stays within this part of the book.");
        return;
      }
      leavePart(forward);
      return;
    }
    const scroll = turnScroll(forward);
    if (!animatedTurns()) {
      scroll();
      return;
    }
    if (shutterTurns()) {
      shutter(forward, scroll);
      return;
    }
    if (typeof text.animate !== "function") {
      scroll();
      return;
    }
    slide(forward, scroll);
  }

  // The next part, or the previous one at its end.
  function leavePart(forward) {
    if (forward) {
      const next = partLink("next");
      if (next) {
        markSequential(next.href);
        go(next.href, { sequential: true });
      } else {
        toast("The end of the book.");
      }
      return;
    }
    const prev = partLink("prev");
    if (prev) {
      markSequential(prev.href);
      go(`${prev.href.split("#")[0]}#end`, { sequential: true });
    }
  }

  // The turns forward, to turn back to exactly the page left: where each started and
  // ended (`scrollY`) and the layout then (turnLayout). A turn back from where the last
  // one ended goes to where it started; the turns that do not lead to the page shown
  // (undone by a swipe let go, left by a scroll or a jump, of another layout) are
  // dropped then. Within a part: a restart starts afresh.
  const turnsMade = [];
  const TURNS_KEPT = 500;
  // How far (in pixels) the page may have settled after a turn and still be its end.
  const TURN_SETTLE = 4;
  // Undoes what the last turn did to turnsMade (a swipe let go scrolls back).
  let undoTurnMade = null;
  // The layout the positions hold for: another width, font, size, line spacing or a
  // late image moves the text.
  function turnLayout() {
    const style = getComputedStyle(text);
    return [
      text.offsetWidth,
      style.fontSize,
      style.lineHeight,
      style.fontFamily,
      document.documentElement.scrollHeight,
    ].join(" ");
  }

  // The scroll of a turn within the part, measured now: the function that makes it.
  // With `later`, the kept line is not lit yet: the scroll returns the function that
  // lights it (a drag lights it once the turn is done).
  function turnScroll(forward) {
    const top = topLimit();
    const bottom = bottomLimit();
    const lineHeight = parseFloat(getComputedStyle(text).lineHeight) || 24;
    const height = bottom - top;
    const key = turnLayout();
    if (!forward) {
      return turnBack(top, bottom, lineHeight, key);
    }
    // The line cut at the bottom edge goes to the top (a line shown whole is not
    // repeated). With the edge in the space between two lines (the margin between
    // paragraphs), the first line past the edge does; without one near, the page
    // ends right after the last whole line before the edge. Else (an image or a table
    // there, or a turn that would hardly move) a page less one line.
    const dir = 1;
    let edge = bottom;
    let line = cutLine();
    let whole = null;
    if (forward && !line) {
      // Found within LINE_SLOP of the bottom edge, a line not cut by it is whole on
      // the page (cutLine did not take it).
      const at = lineAt(bottom - 1);
      if (at && at.top > top && at.top < bottom - 1 && at.bottom <= bottom + 1) {
        whole = at;
        edge = at.bottom;
      } else {
        line = at;
      }
    }
    if (!line) {
      line = lineBeyond(edge, dir, 2 * lineHeight);
      whole = line ? null : whole || lineBeyond(edge, -dir, lineHeight);
    }
    let delta = height - lineHeight;
    let band = [top, top + lineHeight];
    if (line) {
      const aligned = line.top - top;
      if (Math.abs(aligned) >= height / 2) {
        delta = aligned;
        band = [line.top - delta, line.bottom - delta];
      }
    } else if (whole) {
      // Nothing kept to light up.
      delta = whole.bottom + 1 - top;
      band = null;
    }
    return (later = false) => {
      pageTurnUntil = Date.now() + 400;
      // The band in the document, from where it is before the scroll: less than a page
      // before the end of the part (or after its start) the page moves only as far as
      // it can, and the browser may settle the scroll only later (by a few pixels on a
      // phone), so the light goes on the kept line itself, not where a whole turn would
      // have put it.
      const at = window.scrollY + delta;
      // The last page of the part: less than the turn left to scroll forward.
      const room = document.documentElement.scrollHeight - window.innerHeight - window.scrollY;
      const last = room < delta - 1;
      const from = window.scrollY;
      window.scrollBy({ top: delta, behavior: "instant" });
      const made = { from, to: window.scrollY, key };
      turnsMade.push(made);
      if (turnsMade.length > TURNS_KEPT) {
        turnsMade.shift();
      }
      undoTurnMade = () => {
        const i = turnsMade.lastIndexOf(made);
        if (i >= 0) {
          turnsMade.splice(i, 1);
        }
      };
      const light = () => {
        if (band) {
          lightLine(band[0] + at, band[1] + at, last);
        }
      };
      coverCut();
      if (later) {
        return light;
      }
      light();
      return null;
    };
  }

  // The scroll of a turn back (see turnScroll): to where the turn forward that led to
  // the page shown started, else so that the line at the top now (the first line below
  // the top edge) is the line cut by the bottom edge, as a turn forward from there
  // takes it; else (an image or a table at the top) a page less one line. The top of
  // that page may cut a line: turning forward again comes back here exactly. No line
  // is lit; the cover covers the cut line as after any turn.
  function turnBack(top, bottom, lineHeight, key) {
    const height = bottom - top;
    let back = null;
    while (turnsMade.length > 0) {
      const made = turnsMade[turnsMade.length - 1];
      if (made.key === key && Math.abs(made.to - window.scrollY) <= TURN_SETTLE) {
        back = made;
        break;
      }
      turnsMade.pop();
    }
    let delta = -(height - lineHeight);
    if (back) {
      delta = back.from - window.scrollY;
    } else {
      // Past a line covered at the top (lineAbove), which is not the first of the page.
      const first = lineAt(top + 2 * LINE_SLOP + 1) || lineBeyond(top, 1, 2 * lineHeight);
      if (first) {
        const aligned = first.top - bottom;
        if (Math.abs(aligned) >= height / 2) {
          delta = aligned;
        }
      }
    }
    return () => {
      pageTurnUntil = Date.now() + 400;
      window.scrollBy({ top: delta, behavior: "instant" });
      if (back) {
        const i = turnsMade.lastIndexOf(back);
        if (i >= 0) {
          turnsMade.splice(i, 1);
        }
        undoTurnMade = () => {
          turnsMade.push(back);
        };
      } else {
        undoTurnMade = null;
      }
      coverCut();
      return null;
    };
  }

  // The turn without view transitions: the text slides away and back.
  function slide(forward, scroll) {
    const shift = forward ? -TURN_SHIFT : TURN_SHIFT;
    pendingTurn = scroll;
    const out = text.animate(
      [{ transform: "none", opacity: 1 }, { transform: `translateX(${shift}px)`, opacity: 0 }],
      { duration: TURN_OUT_MS, easing: "ease-in" },
    );
    out.addEventListener("finish", () => {
      if (pendingTurn !== scroll) {
        return;
      }
      pendingTurn = null;
      scroll();
      text.animate(
        [{ transform: `translateX(${-shift}px)`, opacity: 0 }, { transform: "none", opacity: 1 }],
        { duration: TURN_IN_MS, easing: "ease-out" },
      );
    }, { signal });
  }

  // The shutter: `scroll` runs once the browser has the picture of the page left,
  // which then slides off over the new page (the classes on the root pick the
  // direction in reader.css).
  function shutter(forward, scroll) {
    document.documentElement.classList.add("sg-turning", forward ? "sg-turn-forward" : "sg-turn-back");
    pendingTurn = scroll;
    const transition = document.startViewTransition(() => {
      if (pendingTurn === scroll) {
        pendingTurn = null;
        scroll();
      }
    });
    const turn = { transition, settle: () => {} };
    turnTransition = turn;
    transition.ready.catch(() => {});
    transition.updateCallbackDone.catch((e) => console.error(e));
    transition.finished.catch(() => {}).finally(() => {
      if (turnTransition === turn) {
        turnTransition = null;
        endShutter();
      }
    });
  }

  // The shutter led by a finger (a swipe within the part): the turn is made at once
  // under the picture of the page left, whose slide stands paused and follows the
  // finger (`move` with the share of the width travelled). `release` with the
  // finger's speed towards the turn (px/ms): the turn is done when the picture went
  // DRAG_DONE of the way or is thrown (DRAG_THROW, at least SWIPE_MIN far), and the
  // slide runs on at the finger's speed (at least as fast as a tap's); else the
  // picture comes back and the page is scrolled back as it lands. `cancel` takes it back. The kept line lights
  // up once the turn is done. Returns null when the turn leaves the part.
  const DRAG_DONE = 1 / 3;
  const DRAG_THROW = 0.4;
  const DRAG_TAP_MS = 350;
  const DRAG_MIN_MS = 80;
  function dragShutter(forward) {
    flushTurn();
    hideBar();
    if (atPartEdge(forward)) {
      return null;
    }
    const scroll = turnScroll(forward);
    const root = document.documentElement;
    root.classList.add("sg-turning", "sg-dragging", forward ? "sg-turn-forward" : "sg-turn-back");
    const before = window.scrollY;
    let after = null;
    let light = null;
    // The picture's slide (once the browser has it), the share travelled, and the end
    // chosen at the release: null while the finger holds it, else "done" or "back".
    let animation = null;
    let share = 0;
    let end = null;
    let speed = 0;
    // No slide to lead (the browser skipped it), or the transition is over: the
    // release only settles the turn.
    let still = false;
    const transition = document.startViewTransition(() => {
      light = scroll(true);
      after = window.scrollY;
    });
    const scrollBack = () => {
      pageTurnUntil = Date.now() + 400;
      window.scrollTo({ top: before, behavior: "instant" });
      undoTurnMade?.();
      undoTurnMade = null;
      coverCut();
    };
    // The turn's outcome made at once: by the next turn, a restart, or the end.
    const settle = () => {
      if (end === "done") {
        light?.();
      } else if (after !== null) {
        scrollBack();
      }
      light = null;
      after = null;
    };
    const turn = { transition, settle };
    turnTransition = turn;
    const finishTurn = () => {
      if (turnTransition === turn) {
        turnTransition = null;
        settle();
        transition.skipTransition();
        endShutter();
      }
    };
    const run = () => {
      if (end === null) {
        return;
      }
      if (still || !animation) {
        if (still) {
          finishTurn();
        }
        return;
      }
      const duration = animation.effect.getComputedTiming().duration;
      const left = end === "done" ? 1 - share : share;
      // The rest of the way at the finger's speed (px/ms over the width), within
      // DRAG_MIN_MS and a tap's time for the whole width.
      const width = window.innerWidth;
      let ms = speed > 0 ? (left * width) / speed : DRAG_TAP_MS * left;
      ms = Math.max(Math.min(ms, DRAG_TAP_MS * left), Math.min(DRAG_MIN_MS, DRAG_TAP_MS * left));
      const rate = ms > 0 ? (left * duration) / ms : 1000;
      animation.playbackRate = end === "done" ? rate : -rate;
      // Back at the start: the page scrolled back in the same frame, before the
      // transition shows the live page.
      animation.addEventListener("finish", finishTurn, { signal });
      animation.play();
    };
    transition.ready.then(() => {
      animation = document.getAnimations().find(
        (a) => a.effect && a.effect.pseudoElement === "::view-transition-old(root)",
      ) || null;
      if (!animation) {
        still = true;
        run();
        return;
      }
      animation.pause();
      animation.currentTime = share * animation.effect.getComputedTiming().duration;
      run();
    }, () => {
      // Skipped by the browser: the turn stands without a picture until the release.
      still = true;
      run();
    });
    transition.updateCallbackDone.catch((e) => console.error(e));
    transition.finished.catch(() => {}).finally(() => {
      still = true;
      run();
    });
    return {
      // The page under the picture moved by a scroll of the browser's own (a swipe
      // drifting into a vertical pan).
      drifted: () => after !== null && Math.abs(window.scrollY - after) > 2,
      move(value) {
        share = Math.min(Math.max(value, 0), 1);
        if (animation && end === null) {
          animation.currentTime = share * animation.effect.getComputedTiming().duration;
        }
      },
      release(towards) {
        if (end !== null) {
          return;
        }
        // A throw counts from SWIPE_MIN on, as a swipe did: a quick twitch of the
        // finger sideways turns nothing.
        const thrown = towards > DRAG_THROW && share * window.innerWidth >= SWIPE_MIN;
        end = thrown || (share >= DRAG_DONE && towards > -DRAG_THROW / 2) ? "done" : "back";
        speed = Math.abs(towards);
        run();
      },
      cancel() {
        if (end === null) {
          end = "back";
          speed = 0;
          run();
        }
      },
    };
  }

  function endShutter() {
    document.documentElement.classList.remove("sg-turning", "sg-dragging", "sg-turn-forward", "sg-turn-back");
  }

  // ---------- Whole lines at the bottom ----------

  // In focus mode a page at rest (after a turn, once scrolling has stopped) shows whole
  // lines only: the text line cut by the bottom edge is covered with the background
  // (`.page-cut`, placed in the document down to the screen bottom, so it stays on that
  // line if a browser toolbar still moves the screen); after a turn that line opens the
  // next page. Not while scrolling, and not for an image or a table at the edge.
  // At the top, the line before the page is covered the same way (`.page-cut-top`): the
  // descenders of that line (all that is left of it) would show below the running head.
  const CUT_IDLE_MS = 150;
  let cutCover = null;
  let topCover = null;

  // The fades of the running head and the status line show while the covers are off
  // (`sg-uncovered`: scrolling, a selection); at rest only the head's does, and only
  // over a line that it cuts (`sg-cut-top`).
  function showFades(moving, cutTop) {
    const root = document.documentElement;
    root.classList.toggle("sg-uncovered", moving);
    root.classList.toggle("sg-cut-top", cutTop);
  }

  // The line that the bottom edge of the page cuts, or null: past the edge and still
  // shown above it. Not a line taller than the page.
  function cutLine() {
    const bottom = bottomLimit();
    const line = lineAt(bottom - 1);
    if (!line || line.bottom <= bottom + 1 || line.top >= bottom - 1) {
      return null;
    }
    return line.top <= topLimit() ? null : line;
  }

  function hideCut() {
    for (const cover of [cutCover, topCover]) {
      if (cover) {
        cover.hidden = true;
      }
    }
    showFades(true, false);
  }

  function makeCover(className) {
    const cover = document.createElement("div");
    cover.className = className;
    cover.setAttribute("aria-hidden", "true");
    document.body.append(cover);
    return cover;
  }

  // The line that starts at the page's top `top`, or null. The boxes of two lines
  // overlap with tight spacing (Literata's by a fifth of a line and more), so it is
  // looked for down to its middle, where the line before no longer wins.
  function lineFrom(top) {
    const lineHeight = parseFloat(getComputedStyle(text).lineHeight) || 24;
    for (let y = top + LINE_SLOP + 1; y <= top + lineHeight; y += 2 * LINE_SLOP) {
      const line = lineAt(y);
      if (line && Math.abs(line.top - top) <= LINE_SLOP) {
        return line;
      }
    }
    return null;
  }

  // How far below the top of its box the letters of `line` start, measured from the
  // line's own letters (an accented capital starts higher): the room a cover may take
  // from it.
  let measuring = null;
  function lettersBelow(line) {
    measuring ||= document.createElement("canvas").getContext("2d");
    // By its middle: the box of a line before it may reach into this one.
    const block = topBlock((line.top + line.bottom) / 2);
    if (!measuring || !block) {
      return 0;
    }
    const start = lineStart(block, line.top);
    const next = lineStart(block, line.top + 3 * LINE_SLOP);
    let letters = Array.from(block.textContent).slice(start, next > start ? next : undefined).join("");
    const style = getComputedStyle(block);
    if (style.textTransform !== "none" || style.fontVariantCaps !== "normal") {
      letters += letters.toUpperCase();
    }
    measuring.font = `${style.fontStyle} ${style.fontWeight} ${style.fontSize} ${style.fontFamily}`;
    const box = measuring.measureText(letters);
    // Less a pixel and a half: the baseline is rounded, the letters' edges are smoothed.
    return Math.max(box.fontBoundingBoxAscent - box.actualBoundingBoxAscent - 1.5, 0) || 0;
  }

  // Where the cover over the line before the page ends, or null without such a line
  // below the running head (below the window's top without one). With a line starting
  // the page, all of the line before it goes, down to the letters of the first line.
  // Else it goes only when it ends by the page's top: not a line reaching into the page,
  // which a turn back may cut, nor one that is seen whole (TOP_SLACK).
  function lineAbove() {
    const top = pageTop();
    const head = Math.min(readingTop(false), top - 4);
    const line = lineAt(head + 1);
    if (!line || line.bottom <= head) {
      return null;
    }
    const first = lineFrom(top);
    if (first) {
      return line.top < first.top - LINE_SLOP
        ? Math.min(line.bottom, first.top + lettersBelow(first))
        : null;
    }
    return line.bottom <= top + LINE_SLOP && line.top < head - topCut(line) ? line.bottom : null;
  }

  function coverTop() {
    const end = lineAbove();
    if (end === null) {
      if (topCover) {
        topCover.hidden = true;
      }
      return;
    }
    topCover ||= makeCover("page-cut-top");
    // From the window's top, under the running head. CSSOM, not a style attribute:
    // allowed by the CSP.
    topCover.style.top = `${window.scrollY}px`;
    topCover.style.height = `${end}px`;
    topCover.hidden = false;
  }

  // Whether a line shows cut below the running head, not covered.
  function cutTop() {
    const head = Math.min(readingTop(false), pageTop() - 4);
    const line = lineAt(head + 1);
    return Boolean(line) && line.top < head - 1 && line.bottom > head && lineAbove() === null;
  }

  function coverCut() {
    // A selection being made: the cover would hide its end on the cut line.
    if (selecting() || !document.documentElement.classList.contains("reading-focus")) {
      hideCut();
      return;
    }
    coverTop();
    showFades(false, cutTop());
    // The line the next turn starts with.
    const line = cutLine();
    if (!line) {
      if (cutCover) {
        cutCover.hidden = true;
      }
      return;
    }
    cutCover ||= makeCover("page-cut");
    const view = window.visualViewport;
    const screenBottom = view ? view.height : window.innerHeight;
    // From its letters on: with tight spacing the line before reaches into its box.
    const start = line.top + lettersBelow(line);
    const top = start + window.scrollY;
    // Not below the document, which would make it longer.
    const height = Math.min(screenBottom - start, document.documentElement.scrollHeight - top);
    // CSSOM, not a style attribute: allowed by the CSP.
    cutCover.style.top = `${top}px`;
    cutCover.style.height = `${Math.max(height, 0)}px`;
    cutCover.hidden = false;
  }

  function setupCut() {
    let timer = 0;
    // A finger on the screen: the page is not at rest, even while it holds still.
    let touching = false;
    const atRest = () => {
      clearTimeout(timer);
      timer = 0;
      if (!touching) {
        coverCut();
      }
    };
    const later = () => {
      clearTimeout(timer);
      timer = setTimeout(atRest, CUT_IDLE_MS);
    };
    window.addEventListener("scroll", () => {
      // A page turn covers the cut itself.
      if (Date.now() < pageTurnUntil) {
        return;
      }
      hideCut();
      // Always armed: `scrollend` only comes sooner, and not after every scroll (one
      // made by a script, or where the browser lacks it).
      later();
    }, { passive: true, signal });
    window.addEventListener("scrollend", atRest, { signal });
    // Gone at once when a selection starts, back once it ends and the page is at rest.
    marksChanged = () => {
      if (selecting()) {
        hideCut();
      } else {
        later();
      }
    };
    window.addEventListener("touchstart", (event) => {
      touching = event.touches.length > 0;
    }, { passive: true, signal });
    for (const type of ["touchend", "touchcancel"]) {
      window.addEventListener(type, (event) => {
        touching = event.touches.length > 0;
        // Covered once the page is at rest (a drag without momentum has no scrollend
        // after the lift).
        if (!touching) {
          later();
        }
      }, { passive: true, signal });
    }
    // Another window height (also a browser toolbar sliding in or out) moves the edge.
    window.addEventListener("resize", later, { signal });
    window.visualViewport?.addEventListener("resize", later, { signal });
    // The text or the status line changes without a scroll: fonts or images arrive,
    // the status line shows page numbers instead of the track.
    if ("ResizeObserver" in window) {
      const observer = new ResizeObserver(later);
      observer.observe(text);
      const status = document.querySelector(".status-line");
      if (status) {
        observer.observe(status);
      }
    }
    coverCut();
  }

  // ---------- The reading place lit after a scroll ----------

  // A scroll down of the reader's own (a finger, the wheel, Space or Page Down, the
  // arrows, the scroll bar), however short, lights up the reading place, where it is
  // once the page is at rest, as a page turn lights its kept line: the line reading
  // goes on from, after the last whole line at the bottom before the scroll (that last
  // line itself when no whole text line follows it on the page: an image or a table,
  // the end of the part, a short scroll). Not a scroll up, back to what was read (nor
  // does a turn back light a line), not when that line has left the screen, after a
  // page turn, a jump (a link, the contents, a search hit) or a reflow, nor during a
  // selection. The wheel's steps with pauses shorter than SCROLL_LINE_IDLE_MS are one
  // scroll (a wheel scroll ends by that pause only: without smooth scrolling every step
  // has its own `scrollend`). The boundary is measured whenever the page is at rest, so
  // a scroll starts from it even when its input comes after the page has moved (a
  // wheel step without smooth scrolling is scrolled before its `wheel` event).
  // Less than this (in pixels) is no scroll: the browser settling a few pixels.
  const SCROLL_LINE_MIN = 2;
  const SCROLL_LINE_IDLE_MS = 200;
  const SCROLL_KEYS = new Set([" ", "PageDown", "PageUp", "ArrowDown", "ArrowUp"]);

  // The last whole text line above the bottom edge at `edge`: the line there when it is
  // whole on the page, else the nearest whole one above (a cut line, or the space
  // between paragraphs at the edge), in document coordinates; null for an image or a
  // table at the edge.
  function bottomLine(edge) {
    const lineHeight = parseFloat(getComputedStyle(text).lineHeight) || 24;
    let line = lineAt(edge - 1);
    if (line && line.bottom > edge + 1) {
      line = lineBeyond(line.top - 1, -1, 2 * lineHeight);
    } else if (!line) {
      line = lineBeyond(edge, -1, 2 * lineHeight);
    }
    return line && { top: line.top + window.scrollY, bottom: line.bottom + window.scrollY };
  }

  // A line cut at the top of the page by up to TOP_SLACK of its box is seen whole: its
  // letters start below the top of the box.
  const TOP_SLACK = 0.25;
  const topCut = (line) => Math.max(1, (line.bottom - line.top) * TOP_SLACK);

  // The edges of the page as the reader sees it: right below the top bar, or right
  // below the running head (a long scroll may leave the line to light there), and above
  // the status line.
  function readableEdges() {
    return { top: topLimit(false), bottom: bottomLimit() };
  }

  function setupScrollLine() {
    // The scroll under way: where it started and the boundary then, or null.
    let scroll = null;
    let timer = 0;
    let touching = false;
    // The page at its last rest: where it was and the boundary then; `restTimer`
    // while a scroll that is not the reader's (or a reflow) has not settled yet.
    let rest = null;
    let restTimer = 0;
    const measure = () => ({ y: window.scrollY, down: bottomLine(readableEdges().bottom) });
    const takeRest = () => {
      clearTimeout(restTimer);
      restTimer = 0;
      rest = measure();
    };
    const restLater = () => {
      clearTimeout(restTimer);
      restTimer = setTimeout(takeRest, SCROLL_LINE_IDLE_MS);
    };
    // A restart (another part in the hub's reader) drops a scroll under way.
    onAbort(() => {
      clearTimeout(timer);
      clearTimeout(restTimer);
      scroll = null;
    });
    const begin = (wheel = false) => {
      if (scroll) {
        scroll.wheel = scroll.wheel || wheel;
        return;
      }
      // From the last rest, unless the page has not settled since it moved.
      const from = rest && !restTimer ? rest : measure();
      scroll = { ...from, spoiled: false, wheel };
    };
    const atRest = () => {
      clearTimeout(timer);
      timer = 0;
      if (touching || !scroll) {
        return;
      }
      const done = scroll;
      scroll = null;
      takeRest();
      const delta = window.scrollY - done.y;
      // Down only: a scroll up goes back to what was read.
      if (done.spoiled || selecting() || delta < SCROLL_LINE_MIN) {
        return;
      }
      const seen = done.down;
      if (!seen) {
        return;
      }
      const edges = readableEdges();
      const readable = (line) =>
        line &&
        line.top - window.scrollY >= edges.top - topCut(line) &&
        line.bottom - window.scrollY <= edges.bottom + 1;
      // The line reading goes on from: the next one below the boundary, now on the
      // page; the boundary itself when there is none (an image or a table below it,
      // the end of the part) or it is not whole on the page yet.
      let line = seen;
      const lineHeight = parseFloat(getComputedStyle(text).lineHeight) || 24;
      const found = lineBeyond(seen.bottom - window.scrollY + 1, 1, 3 * lineHeight);
      const next = found && { top: found.top + window.scrollY, bottom: found.bottom + window.scrollY };
      if (readable(next)) {
        line = next;
      }
      if (readable(line)) {
        lightLine(line.top, line.bottom, false);
      }
    };
    const later = () => {
      clearTimeout(timer);
      timer = setTimeout(atRest, SCROLL_LINE_IDLE_MS);
    };
    const input = (wheel = false) => {
      begin(wheel);
      // Ends a scroll that never came (the end of the part, a tap).
      later();
    };
    window.addEventListener("wheel", (event) => {
      if (!event.ctrlKey) {
        input(true);
      }
    }, { passive: true, signal });
    window.addEventListener("keydown", (event) => {
      const target = event.target;
      if (
        !SCROLL_KEYS.has(event.key) ||
        event.ctrlKey || event.metaKey || event.altKey ||
        (target instanceof Element && target.closest("input, textarea, select, [contenteditable]"))
      ) {
        return;
      }
      input();
    }, { signal });
    // The scroll bar: a press beside the page's content box.
    window.addEventListener("mousedown", (event) => {
      if (event.clientX >= document.documentElement.clientWidth) {
        input();
      }
    }, { passive: true, signal });
    window.addEventListener("touchstart", (event) => {
      touching = event.touches.length > 0;
      if (event.touches.length > 1 && scroll) {
        // A pinch.
        scroll.spoiled = true;
      }
      input();
    }, { passive: true, signal });
    for (const type of ["touchend", "touchcancel"]) {
      window.addEventListener(type, (event) => {
        touching = event.touches.length > 0;
        if (!touching) {
          later();
        }
      }, { passive: true, signal });
    }
    // A link or a button (a note, the contents, the track, Back to text) moves the page
    // itself.
    document.addEventListener("click", (event) => {
      if (
        scroll &&
        event.target instanceof Element &&
        event.target.closest("a[href], button, summary, [role='button']")
      ) {
        scroll.spoiled = true;
      }
    }, { capture: true, signal });
    window.addEventListener("hashchange", () => {
      if (scroll) {
        scroll.spoiled = true;
      }
    }, { signal });
    window.addEventListener("scroll", () => {
      if (!scroll) {
        // Not the reader's (a jump, a turn, a reflow): measured once it settles.
        restLater();
        return;
      }
      if (Date.now() < pageTurnUntil || Date.now() < layoutScrollUntil) {
        scroll.spoiled = true;
      }
      later();
    }, { passive: true, signal });
    window.addEventListener("scrollend", () => {
      if (scroll && !scroll.wheel) {
        atRest();
      }
    }, { signal });
    // The text moving without a scroll (fonts, images, another width or setting).
    if ("ResizeObserver" in window) {
      const observer = new ResizeObserver(() => {
        if (!scroll) {
          restLater();
        }
      });
      observer.observe(text);
      onAbort(() => observer.disconnect());
    }
    takeRest();
  }

  // The link in the text nearest to the point, within LINK_REACH.
  function linkNear(x, y) {
    let nearest = null;
    let distance = LINK_REACH;
    for (const link of text.querySelectorAll("a[href]")) {
      for (const rect of link.getClientRects()) {
        if (rect.bottom < y - LINK_REACH || rect.top > y + LINK_REACH) {
          continue;
        }
        const dx = Math.max(rect.left - x, 0, x - rect.right);
        const dy = Math.max(rect.top - y, 0, y - rect.bottom);
        const d = Math.hypot(dx, dy);
        if (d <= distance) {
          nearest = link;
          distance = d;
        }
      }
    }
    return nearest;
  }

  // Whether a touch at `target` may turn a page.
  function turnsPages(target) {
    // During a shutter the touch goes to the root (over the transition's pictures).
    const shuttering = turnTransition !== null && target === document.documentElement;
    if (!shuttering && (!(target instanceof Element) || !article.contains(target))) {
      return false;
    }
    // In the quote mode a tap on a link takes its word.
    const controls = "button, input, textarea, select, summary, label, .mark-popup";
    if (target.closest(quoting ? controls : `a, ${controls}`)) {
      return false;
    }
    const selection = window.getSelection();
    if ((selection && !selection.isCollapsed) || (popup && (!quoting || formOpen)) || notePanel) {
      return false;
    }
    if (document.querySelector(":popover-open")) {
      return false;
    }
    for (let el = target; el && el !== text; el = el.parentElement) {
      if (el.scrollWidth > el.clientWidth + 1) {
        const overflow = getComputedStyle(el).overflowX;
        if (overflow === "auto" || overflow === "scroll") {
          return false;
        }
      }
    }
    return true;
  }

  function setupPaging() {
    // The previous part opened at its end.
    if (window.location.hash === "#end") {
      history.replaceState(history.state, "", window.location.pathname + window.location.search);
      pageTurnUntil = Date.now() + 400;
      window.scrollTo({ top: document.documentElement.scrollHeight, behavior: "instant" });
    }
    if (!coarse.matches) {
      return;
    }
    let start = null;
    document.addEventListener("touchstart", (event) => {
      const touch = event.touches[0];
      start = event.touches.length === 1 && turnsPages(event.target)
        ? {
          x: touch.clientX,
          y: touch.clientY,
          t: Date.now(),
          edge: touch.clientX < EDGE || touch.clientX > window.innerWidth - EDGE,
          // A link under the picture of the page left is not the one seen there.
          shutter: turnTransition !== null,
          // The finger's last DRAG_SPEED_MS (for its speed at the release).
          track: [{ x: touch.clientX, t: performance.now() }],
          // The shutter it leads, or null; `still` once it is a scroll or a swipe
          // out of the part instead.
          drag: null,
          still: false,
          forward: false,
        }
        : null;
    }, { passive: true, signal });
    const canDrag = shutterTurns;
    const record = (touch) => {
      const now = performance.now();
      start.track.push({ x: touch.clientX, t: now });
      while (start.track.length > 2 && now - start.track[0].t > DRAG_SPEED_MS) {
        start.track.shift();
      }
    };
    document.addEventListener("touchmove", (event) => {
      if (event.touches.length > 1) {
        start?.drag?.cancel();
        start = null;
        return;
      }
      if (!start || start.edge) {
        return;
      }
      const touch = event.touches[0];
      record(touch);
      const dx = touch.clientX - start.x;
      const dy = touch.clientY - start.y;
      if (!start.drag && !start.still) {
        if (Math.abs(dx) >= DRAG_SLOP && Math.abs(dx) > 2 * Math.abs(dy) && canDrag()) {
          start.forward = dx < 0;
          start.drag = dragShutter(start.forward);
          // Out of the part: the swipe opens the next part at the release, as before.
          start.still = !start.drag;
        } else if (Math.abs(dy) >= DRAG_SLOP) {
          start.still = true;
        }
      }
      if (start.drag) {
        if (start.drag.drifted()) {
          start.drag.cancel();
          start = null;
          return;
        }
        start.drag.move((start.forward ? -dx : dx) / window.innerWidth);
      }
    }, { passive: true, signal });
    document.addEventListener("touchcancel", () => {
      start?.drag?.cancel();
      start = null;
    }, { passive: true, signal });
    document.addEventListener("touchend", (event) => {
      if (!start || event.touches.length > 0) {
        return;
      }
      const touch = event.changedTouches[0];
      if (start.drag) {
        record(touch);
        const first = start.track[0];
        const last = start.track[start.track.length - 1];
        const elapsed = last.t - first.t;
        const speed = elapsed > 0 ? (last.x - first.x) / elapsed : 0;
        start.drag.release(start.forward ? -speed : speed);
        start = null;
        return;
      }
      const dx = touch.clientX - start.x;
      const dy = touch.clientY - start.y;
      const dt = Date.now() - start.t;
      const edge = start.edge;
      const overShutter = start.shutter;
      start = null;
      if (Math.abs(dx) >= SWIPE_MIN && Math.abs(dx) > 2 * Math.abs(dy) && dt <= SWIPE_MS) {
        if (!edge) {
          turnPage(dx < 0);
        }
        return;
      }
      if (Math.abs(dx) > TAP_SLOP || Math.abs(dy) > TAP_SLOP || dt > TAP_MS) {
        return;
      }
      // No click, and no double tap for the browser (a word selection or a zoom).
      event.preventDefault();
      // Long enough for the browser's double tap (about 300 ms), short enough not to
      // drop a long press soon after the tap.
      tapSelectionUntil = Date.now() + 350;
      if (quoting) {
        tapWord(touch.clientX, touch.clientY);
        return;
      }
      const link = overShutter ? null : linkNear(touch.clientX, touch.clientY);
      if (link) {
        link.click();
        return;
      }
      const share = touch.clientX / window.innerWidth;
      if (share < TAP_ZONE) {
        turnPage(false);
      } else if (share > 1 - TAP_ZONE) {
        turnPage(true);
      } else {
        toggleBar();
      }
    }, { signal });
    // A selection the browser makes of quick taps all the same.
    document.addEventListener("selectionchange", () => {
      const selection = window.getSelection();
      if (Date.now() < tapSelectionUntil && selection && !selection.isCollapsed) {
        selection.removeAllRanges();
      }
    }, { signal });
  }

  // ---------- Notes: the preview and the way back ----------

  // A note link opens the note in a panel at the bottom instead of leaving the text;
  // a note in another part is taken from that part's page (fetched once). "Open in
  // notes" in the panel, and any other link in the text to a place in the book,
  // remember where the reader was: the page they lead to shows "Back to text" in the
  // status line (and above the text when the status line is hidden), which returns
  // there, and an x beside it that stays here. Until one of them is used the reading
  // position is not saved; reading on past the link's target until a position is
  // saved drops the way back as well (`leftReturn`).
  // Ctrl/Cmd/Shift-clicks stay plain links.
  // Into another part, the way back is the browser's Back when the page left is the
  // entry before this one (its `returnToken` in `history.state`): the browser shows that
  // page again as it was (from its page cache), so the hub's reader does not open the
  // book again (slow, and slower still without the internet). The page left keeps
  // its block in its address, for a browser that loads it again.
  const RETURN_KEY = "shelfgauge-return";
  const notePages = new Map();
  let notePanel = null;
  let noteRef = null;

  function here() {
    return window.location.pathname + window.location.search;
  }

  function readReturn() {
    try {
      return JSON.parse(sessionStorage.getItem(RETURN_KEY) || "null");
    } catch (e) {
      return null;
    }
  }

  function writeReturn(state) {
    try {
      if (state) {
        sessionStorage.setItem(RETURN_KEY, JSON.stringify(state));
      } else {
        sessionStorage.removeItem(RETURN_KEY);
      }
    } catch (e) {
      // Not remembered: no way back.
    }
  }

  // A link to a place in this book (this part or another one).
  function bookLink(a) {
    const url = new URL(a.href, window.location.href);
    return url.origin === window.location.origin && url.pathname === window.location.pathname
      ? url
      : null;
  }

  function rememberReturn(url) {
    const block = topBlock();
    const to = url.pathname + url.search;
    writeReturn({
      from: here(),
      block: block ? block.id : null,
      y: window.scrollY,
      to,
      target: decodeURIComponent(url.hash.slice(1)),
      token: Math.random().toString(36).slice(2),
    });
    if (block && to !== here()) {
      history.replaceState(history.state, "", `${here()}#${block.id}`);
    }
  }

  // False while the way back is pending and `block` is not past the link's target
  // (in the notes it never is: no position is saved there); otherwise the way back
  // is dropped and the position may be saved.
  function leftReturn(block) {
    const state = readReturn();
    if (!state || state.to !== here()) {
      return true;
    }
    const target = state.target && document.getElementById(state.target);
    if (
      target &&
      (block === target ||
        target.contains(block) ||
        !(target.compareDocumentPosition(block) & Node.DOCUMENT_POSITION_FOLLOWING))
    ) {
      return false;
    }
    writeReturn(null);
    hideReturn();
    return true;
  }

  // The way back is shown with its x ("Stay here"); in the status line the pair
  // takes the place of the track and the figure (`returning`, reader.css).
  function showReturn(state) {
    const href = state.from + (state.block ? `#${state.block}` : "");
    for (const link of document.querySelectorAll(".back-to-text")) {
      link.href = href;
      link.hidden = false;
    }
    markReturn(true);
  }

  function hideReturn() {
    for (const link of document.querySelectorAll(".back-to-text")) {
      link.hidden = true;
    }
    markReturn(false);
  }

  function markReturn(on) {
    for (const close of document.querySelectorAll(".return-close")) {
      close.hidden = !on;
    }
    const line = document.querySelector(".status-line");
    if (line) {
      line.classList.toggle("returning", on);
    }
  }

  function closeNote() {
    if (!notePanel) {
      return;
    }
    notePanel.remove();
    notePanel = null;
    if (noteRef) {
      noteRef.focus({ preventScroll: true });
      noteRef = null;
    }
  }

  // The note a link leads to, as nodes for the panel (no ids, no note title); null if
  // it cannot be found.
  async function noteContent(url) {
    let doc = document;
    const page = url.pathname + url.search;
    if (page !== here()) {
      if (!notePages.has(page)) {
        notePages.set(page, source.page(page));
      }
      try {
        doc = await notePages.get(page);
      } catch (e) {
        notePages.delete(page);
        return null;
      }
    }
    const target = doc.getElementById(decodeURIComponent(url.hash.slice(1)));
    if (!target) {
      return null;
    }
    // In a notes body the note is the section around its title; elsewhere the block.
    const section = target.closest(".notes section");
    const clone = (section || target).cloneNode(true);
    if (section) {
      for (const title of clone.querySelectorAll(":scope > .title")) {
        title.remove();
      }
    }
    clone.removeAttribute("id");
    for (const el of clone.querySelectorAll("[id]")) {
      el.removeAttribute("id");
    }
    return document.importNode(clone, true);
  }

  // On a wide screen the panel sits under the text column (beside the sidebar), not
  // in the middle of the window; on a phone it spans the screen (CSS).
  function alignNote() {
    if (!notePanel) {
      return;
    }
    const style = notePanel.style;
    if (window.matchMedia("(max-width: 48rem)").matches) {
      style.left = style.right = style.width = style.maxWidth = "";
      return;
    }
    const rect = text.getBoundingClientRect();
    style.left = `${Math.max(rect.left - 16, 8)}px`;
    style.right = "auto";
    style.width = `${Math.min(rect.width + 32, window.innerWidth - 16)}px`;
    style.maxWidth = "none";
  }

  // The note panel, opened from `ref` (focused again when it closes), titled
  // `heading`, with "Open in notes" when `url` is given; returns the panel and its
  // body, which the caller fills.
  function showNotePanel(ref, heading, url) {
    closeNote();
    noteRef = ref;
    const panel = document.createElement("div");
    panel.className = "note-panel";
    panel.setAttribute("role", "dialog");
    panel.setAttribute("aria-label", heading);
    panel.tabIndex = -1;
    panel.lang = "en";
    const head = document.createElement("div");
    head.className = "note-head";
    const title = document.createElement("span");
    title.className = "note-label";
    title.textContent = heading;
    head.append(title);
    if (url) {
      const open = document.createElement("a");
      open.className = "note-open";
      open.href = url.href;
      open.textContent = "Open in notes";
      open.addEventListener("click", () => rememberReturn(url), { signal });
      head.append(open);
    }
    const close = document.createElement("button");
    close.type = "button";
    close.className = "icon-button note-close";
    close.setAttribute("aria-label", "Close");
    close.title = "Close (Esc)";
    close.textContent = "×";
    close.addEventListener("click", closeNote, { signal });
    head.append(close);
    const body = document.createElement("div");
    body.className = "note-body";
    panel.append(head, body);
    document.body.append(panel);
    notePanel = panel;
    alignNote();
    panel.focus({ preventScroll: true });
    return { panel, body };
  }

  // The whole note of a quote in the Quotes tab, from the start of it shown there; a
  // note on a place (`data-href`) gets a link to that place in its head.
  function openQuoteNote(button) {
    const note = button.querySelector(".mark-note-text");
    const { panel, body } = showNotePanel(button, "Note", null);
    if (button.dataset.href) {
      const go = document.createElement("a");
      go.className = "note-open";
      go.href = button.dataset.href;
      go.textContent = "Go to the place";
      go.addEventListener("click", () => {
        markJump(go.href);
        noteRef = null;
        closeNote();
        // On a phone the sidebar under the panel closes too, so the text is seen.
        if (window.matchMedia("(max-width: 48rem)").matches && document.body.classList.contains("sidebar-shown")) {
          document.body.classList.remove("sidebar-shown");
          document.querySelector(".sidebar-toggle")?.setAttribute("aria-expanded", "false");
        }
      }, { signal });
      panel.querySelector(".note-close").before(go);
    }
    const p = document.createElement("p");
    p.className = "quote-note";
    p.textContent = note ? note.textContent : "";
    body.append(p);
  }

  async function openNote(a, url) {
    const label = a.textContent.replace(/[[\]()]/g, "").trim();
    const { panel, body } = showNotePanel(a, label ? `Note ${label}` : "Note", url);
    body.lang = document.documentElement.lang;
    body.textContent = "Loading…";
    const content = await noteContent(url);
    if (notePanel !== panel) {
      return;
    }
    if (!content) {
      // Not found here: go there, with the way back.
      closeNote();
      rememberReturn(url);
      go(url.href);
      return;
    }
    body.textContent = "";
    body.append(content);
  }

  function setupNotes() {
    const state = readReturn();
    if (state && state.to === here()) {
      showReturn(state);
      if (state.token && state.from !== here()) {
        history.replaceState(Object.assign({}, history.state, { returnToken: state.token }), "");
      }
    } else if (state) {
      writeReturn(null);
    }
    // Shown again from the browser's page cache (Back): without the note left open,
    // and with the way back only if it still leads from here (as on a new load).
    window.addEventListener("pageshow", (event) => {
      if (event.persisted) {
        noteRef = null;
        closeNote();
        const again = readReturn();
        if (again && again.to === here()) {
          showReturn(again);
        } else {
          hideReturn();
        }
      }
    }, { signal });
    // The x: the reader stays here. The way back is forgotten, so the position is
    // saved again from here on (`leftReturn`), and the status line shows the track.
    for (const close of document.querySelectorAll(".return-close")) {
      close.addEventListener("click", () => {
        writeReturn(null);
        hideReturn();
      }, { signal });
    }
    for (const link of document.querySelectorAll(".back-to-text")) {
      link.addEventListener("click", (event) => {
        const back = readReturn();
        writeReturn(null);
        hideReturn();
        // Within this page: back to where the reader was, without a reload.
        if (back && back.from === here()) {
          event.preventDefault();
          window.scrollTo({ top: back.y, behavior: "instant" });
        } else {
          // Leaving this page must not save the place the link led to.
          suspendPosition();
          if (back && back.token && history.state && history.state.returnToken === back.token) {
            event.preventDefault();
            history.back();
          }
        }
      }, { signal });
    }
    text.addEventListener("click", (event) => {
      const a = event.target.closest("a[href]");
      if (!a || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.button !== 0) {
        return;
      }
      const url = bookLink(a);
      if (!url || !url.hash) {
        return;
      }
      if (a.classList.contains("note-ref")) {
        event.preventDefault();
        openNote(a, url);
        return;
      }
      rememberReturn(url);
      if (url.pathname + url.search === here()) {
        // A jump within this part: the browser scrolls, the way back shows now.
        setTimeout(() => showReturn(readReturn()), 0);
      }
    }, { signal });
    document.addEventListener("click", (event) => {
      const quoteNote = event.target instanceof Element && event.target.closest(".mark-note-open");
      if (quoteNote) {
        openQuoteNote(quoteNote);
      }
    }, { signal });
    // A click elsewhere closes the panel; in the capture phase, so that a tap on the
    // dimmed page beside a phone's sidebar (which app.js stops there) closes it too.
    document.addEventListener("click", (event) => {
      if (
        notePanel &&
        !notePanel.contains(event.target) &&
        !(event.target instanceof Element && event.target.closest(".note-ref, .mark-note-open"))
      ) {
        closeNote();
      }
    }, { capture: true, signal });
    window.addEventListener("resize", alignNote, { signal });
    document.addEventListener("keydown", (event) => {
      if (notePanel && event.key === "Escape") {
        event.preventDefault();
        event.stopImmediatePropagation();
        closeNote();
      }
    }, { capture: true, signal });
  }

  // ---------- Search in the book ----------

  // The server searches the whole book (`/book/{id}/find?q=`) and lists the results
  // in the Search tab; each links to `read?part=<n>&find=<query>&hit=<k>#<block>`.
  // Here the matches of the query in this part are highlighted, with the same
  // normalization as the server (crates/shelfgauge-core/src/annotations/find.rs; both are tested with
  // tests/fixtures/find/normalize.json): one code point at a time lowercased, ё → е,
  // ς → σ, Latin letters without their diacritics (é → e; a combining mark after a
  // Latin letter dropped; й stays), ’ and ʼ → ', soft hyphens and zero-width
  // characters dropped, whitespace runs → one space. Offsets count code points, like
  // anchors.
  const FIND_DEBOUNCE_MS = 250;
  const FIND_MIN = 2;
  const FIND_MAX = 100;
  const FIND_MAX_RAW = 1000;

  function findDropped(c) {
    return c === 0xad || (c >= 0x200b && c <= 0x200d) || c === 0x2060 || c === 0xfeff;
  }

  // The same explicit list as the server (JavaScript's `\s` differs from Rust's).
  function findSpace(c) {
    return (
      (c >= 0x09 && c <= 0x0d) ||
      c === 0x20 ||
      c === 0xa0 ||
      c === 0x1680 ||
      (c >= 0x2000 && c <= 0x200a) ||
      c === 0x2028 ||
      c === 0x2029 ||
      c === 0x202f ||
      c === 0x205f ||
      c === 0x3000
    );
  }

  // A Latin letter: the same blocks as `is_latin` in crates/shelfgauge-core/src/fold.rs.
  function findLatin(c) {
    return (
      (c >= 0x41 && c <= 0x5a) ||
      (c >= 0x61 && c <= 0x7a) ||
      (c >= 0xc0 && c <= 0x24f) ||
      (c >= 0x1e00 && c <= 0x1eff) ||
      (c >= 0x2c60 && c <= 0x2c7f) ||
      (c >= 0xa720 && c <= 0xa7ff) ||
      (c >= 0xab30 && c <= 0xab6f)
    );
  }

  const FIND_MARK = /\p{M}/u;

  // The normalized text, and for each of its UTF-16 units the original code point
  // range it comes from.
  function findNormalize(s) {
    let out = "";
    const starts = [];
    const ends = [];
    let inSpace = false;
    // The last pushed character is a Latin letter: a combining mark after it is
    // dropped, its range joined to the letter's.
    let afterLatin = false;
    let i = 0;
    for (const ch of s) {
      const c = ch.codePointAt(0);
      if (findDropped(c)) {
        i += 1;
        continue;
      }
      if (afterLatin && c >= 0x300 && FIND_MARK.test(ch)) {
        for (let k = ends.length - 1; k >= 0 && starts[k] === starts[ends.length - 1]; k -= 1) {
          ends[k] = i + 1;
        }
        i += 1;
        continue;
      }
      afterLatin = false;
      if (findSpace(c)) {
        if (inSpace) {
          ends[ends.length - 1] = i + 1;
        } else {
          out += " ";
          starts.push(i);
          ends.push(i + 1);
          inSpace = true;
        }
        i += 1;
        continue;
      }
      inSpace = false;
      let lower = "";
      if (c === 0x2019 || c === 0x2bc) {
        lower = "'";
      } else if (c < 0x80) {
        lower = ch.toLowerCase();
        afterLatin = findLatin(c);
      } else {
        // One code point at a time: no context rules (final sigma).
        for (const l of ch.toLowerCase()) {
          if (l === "ё") {
            lower += "е";
            afterLatin = false;
          } else if (l === "ς") {
            lower += "σ";
            afterLatin = false;
          } else if (findLatin(l.codePointAt(0))) {
            // The letter without its marks (é → e).
            for (const part of l.normalize("NFD")) {
              if (!FIND_MARK.test(part)) {
                lower += part;
              }
            }
            afterLatin = true;
          } else if (afterLatin && FIND_MARK.test(l)) {
            // The mark lowercasing puts after a Latin letter (İ → i̇).
          } else {
            lower += l;
            afterLatin = false;
          }
        }
      }
      for (let k = 0; k < lower.length; k += 1) {
        starts.push(i);
        ends.push(i + 1);
      }
      out += lower;
      i += 1;
    }
    return { text: out, starts, ends };
  }

  // The normalized, trimmed query, or null if it is not searched.
  function findQuery(raw) {
    if (cpLength(raw) > FIND_MAX_RAW) {
      return null;
    }
    const query = findNormalize(raw).text.replace(/^ +| +$/g, "");
    const length = cpLength(query);
    return length >= FIND_MIN && length <= FIND_MAX ? query : null;
  }

  // The code point ranges of the matches of `query` (normalized) in `s`: left to
  // right, without overlaps.
  function findMatches(s, query) {
    const n = findNormalize(s);
    const hits = [];
    let from = 0;
    for (;;) {
      const at = n.text.indexOf(query, from);
      if (at < 0) {
        break;
      }
      hits.push([n.starts[at], n.ends[at + query.length - 1]]);
      from = at + query.length;
    }
    return hits;
  }

  // For the browser test of the shared table.
  window.shelfgaugeFind = {
    normalize: (s) => findNormalize(s).text,
    query: findQuery,
    matches: findMatches,
  };

  // The top bar's search field searches the book in reading mode.
  const findForm = document.querySelector(".topbar .find-form");
  const findInput = findForm && findForm.querySelector(".find-input");
  // The query whose matches are highlighted ("" for none).
  let findShown = "";

  function clearFindMarks() {
    for (const mark of text.querySelectorAll("mark.sg-find")) {
      mark.replaceWith(...mark.childNodes);
    }
    text.normalize();
  }

  // The result followed to this page: its list item, if it is in this part.
  function currentFindItem() {
    return sidebar ? sidebar.querySelector(".find-hits li.current") : null;
  }

  // Highlights the matches of `raw` in this part; the followed result stronger.
  function highlightFind(raw) {
    const query = raw ? findQuery(raw) : null;
    findShown = query ? raw : "";
    if (!canHighlight) {
      clearFindMarks();
    }
    const ranges = [];
    let current = null;
    if (query) {
      const item = currentFindItem();
      for (const leaf of leaves()) {
        for (const [start, end] of findMatches(blockText(leaf), query)) {
          const a = domPoint(leaf, start);
          const b = domPoint(leaf, end);
          const range = document.createRange();
          range.setStart(a.node, a.offset);
          range.setEnd(b.node, b.offset);
          if (
            item &&
            !current &&
            item.dataset.block === leaf.id &&
            Number(item.dataset.start) === start
          ) {
            current = range;
          } else {
            ranges.push(range);
          }
        }
      }
    }
    if (canHighlight) {
      CSS.highlights.set("sg-find", new Highlight(...ranges));
      CSS.highlights.set("sg-find-current", new Highlight(...(current ? [current] : [])));
    } else {
      // All ranges first, then wrap from the end so earlier ranges stay valid.
      const all = ranges.map((range) => [range, "sg-find"]);
      if (current) {
        all.push([current, "sg-find current"]);
      }
      all.sort((x, y) => x[0].compareBoundaryPoints(Range.START_TO_START, y[0]));
      for (const [range, className] of all.reverse()) {
        wrapRange(range, className);
      }
    }
  }

  // The page URL with the query (none for an empty one) and without a followed result.
  function setFindUrl(raw) {
    const url = new URL(window.location.href);
    if (raw.trim()) {
      url.searchParams.set("find", raw);
    } else {
      url.searchParams.delete("find");
    }
    url.searchParams.delete("hit");
    history.replaceState(history.state, "", url);
  }

  // Clears the search: field, results, highlights and URL. Whether there was one.
  let clearFind = () => false;
  // Goes to the next (1) or previous (-1) result; whether there was one.
  let stepFind = () => false;
  // Leaves focus mode (set by setupSettings).
  let leaveFocus = () => {};

  function setupFind() {
    if (!findForm || !findInput || !sidebar) {
      return;
    }
    const results = () => sidebar.querySelector(".find-results");
    const tab = sidebar.querySelector('.reader-tabs a[data-tab="find"]');
    const panel = document.getElementById("tab-find");
    // The tab shown before the results, to go back to when the search is cleared.
    let before = null;
    let controller = null;
    let timer = null;

    // Shows or hides the Search tab: it exists only while there is a query.
    function showResults(on) {
      if (!tab || !panel) {
        return;
      }
      if (on && tab.hidden) {
        const active = sidebar.querySelector(".reader-tabs a.active");
        before = active && active !== tab ? active.dataset.tab : null;
      }
      const wasActive = tab.classList.contains("active");
      tab.hidden = !on;
      panel.hidden = !on;
      if (on) {
        showTab("find", false);
      } else if (wasActive) {
        showTab(before || storageGet(TAB_KEY) || "toc", false);
      }
    }

    // The sidebar must be visible for the results (not in focus mode).
    function openSidebar() {
      leaveFocus();
      const toggle = document.querySelector(".sidebar-toggle");
      if (toggle && toggle.getAttribute("aria-expanded") !== "true") {
        toggle.click();
      }
    }

    // The tab shows the number of matches the results carry.
    function syncTab() {
      if (!tab) {
        return;
      }
      const list = results();
      tab.querySelector(".tab-count").textContent = list.dataset.tabCount || "";
      tab.title = list.dataset.tabTitle || "Search results";
      tab.setAttribute("aria-label", tab.title);
    }

    function replaceResults(html) {
      const template = document.createElement("template");
      template.innerHTML = html.trim();
      const replacement = template.content.firstElementChild;
      if (replacement) {
        results().replaceWith(replacement);
      }
      syncTab();
      syncPager();
    }

    async function search(raw) {
      clearTimeout(timer);
      if (controller) {
        controller.abort();
        controller = null;
      }
      setFindUrl(raw);
      if (!raw.trim()) {
        replaceResults('<div class="find-results" data-tab-count="" data-tab-title="Search results"></div>');
        highlightFind("");
        showResults(false);
        return;
      }
      controller = new AbortController();
      const signal = controller.signal;
      try {
        const html = await source.find(raw, signal);
        if (signal.aborted) {
          return;
        }
        replaceResults(html);
        highlightFind(raw);
        openSidebar();
        showResults(true);
      } catch (e) {
        if (e.name !== "AbortError") {
          toast(`Could not search: ${e.message}`);
        }
      }
    }

    clearFind = () => {
      if (!findShown && !findInput.value && (!tab || tab.hidden)) {
        return false;
      }
      findInput.value = "";
      search("");
      return true;
    };

    // Without a followed result: the first result after the top of the screen (or
    // the last one before it).
    function nextFrom(items, delta) {
      const part = Number(findForm.dataset.part) || 1;
      const top = topBlock();
      const here = top ? Number(top.id.slice(1)) : 0;
      const after = (item) => {
        const p = Number(item.dataset.part);
        const n = Number(item.dataset.block.slice(1));
        return p > part || (p === part && n >= here);
      };
      if (delta > 0) {
        return items.find(after) || null;
      }
      const earlier = items.filter((item) => !after(item));
      return earlier[earlier.length - 1] || null;
    }

    stepFind = (delta) => {
      const items = Array.from(sidebar.querySelectorAll(".find-hits li[data-hit]"));
      if (!items.length) {
        return false;
      }
      const current = items.indexOf(currentFindItem());
      const target = current >= 0 ? items[current + delta] : nextFrom(items, delta);
      if (!target) {
        toast(delta > 0 ? "No more matches." : "This is the first match.");
        return true;
      }
      go(target.querySelector("a").href);
      return true;
    };

    // A phone shows the field as a magnifier that opens over the top bar while it is
    // typed in (style.css): Enter closes it, so the results are seen; ✕ ends the search.
    const narrow = window.matchMedia("(max-width: 48rem)");
    findForm.addEventListener("submit", (event) => {
      event.preventDefault();
      search(findInput.value);
      if (narrow.matches) {
        findInput.blur();
      }
    }, { signal });
    const close = findForm.querySelector(".find-close");
    if (close) {
      close.hidden = false;
      // A press would take the focus from the field, and the closed field the button.
      for (const type of ["pointerdown", "mousedown"]) {
        close.addEventListener(type, (e) => e.preventDefault(), { signal });
      }
      close.addEventListener("click", () => {
        clearFind();
        findInput.blur();
      }, { signal });
    }
    findInput.addEventListener("input", () => {
      clearTimeout(timer);
      const raw = findInput.value;
      if (!raw.trim()) {
        search("");
      } else {
        timer = setTimeout(() => search(raw), FIND_DEBOUNCE_MS);
      }
    }, { signal });
    // Esc in the field only leaves it (app.js blurs it), so that `n` works next; a
    // second Esc clears the search. Chrome would clear a search field instead.
    findInput.addEventListener("keydown", (event) => {
      if (event.key === "Escape") {
        event.preventDefault();
      }
    }, { signal });
    document.addEventListener("keydown", (event) => {
      if (event.ctrlKey || event.metaKey || event.altKey) {
        return;
      }
      const target = event.target;
      const typing =
        target instanceof HTMLInputElement ||
        target instanceof HTMLTextAreaElement ||
        target instanceof HTMLSelectElement ||
        (target instanceof HTMLElement && target.isContentEditable);
      if (typing) {
        return;
      }
      if (event.key === "/" || event.key === "s") {
        // app.js leaves these keys alone once they are handled here.
        event.preventDefault();
        // Focus mode hides the top bar with the field.
        leaveFocus();
        findInput.focus();
        findInput.select();
      } else if (event.key === "n" || event.key === "N") {
        if (stepFind(event.key === "n" ? 1 : -1)) {
          event.preventDefault();
        }
      }
    }, { signal });

    const raw = opened.get("find") || "";
    if (raw.trim()) {
      showResults(true);
      highlightFind(raw);
      const showItem = () => {
        const item = currentFindItem();
        if (item) {
          const offset = item.getBoundingClientRect().top - sidebar.getBoundingClientRect().top;
          // In a page kept open, a result in sight stays where it is.
          const head = sidebar.querySelector(".sidebar-head").getBoundingClientRect().height;
          if (document.readyState !== "complete" || offset < head || offset > sidebar.clientHeight - 40) {
            sidebar.scrollTop += offset - sidebar.clientHeight / 3;
          }
        }
      };
      if (document.readyState === "complete") {
        showItem();
      } else {
        // After app.js has scrolled the sidebar to the current Contents entry.
        document.addEventListener("DOMContentLoaded", showItem, { signal });
      }
    }
  }

  // ---------- Reader settings and focus mode ----------

  // Runs `change` (which reflows the text) and scrolls back to the same place: the
  // block at the top of the screen, at the same share of its height (or at the same
  // distance below the top bar when it starts below it).
  function keepPlace(change) {
    // The scroll back is no jump of the reader's (the reading position).
    layoutScrollUntil = Date.now() + 500;
    const block = topBlock();
    let share = null;
    let offset = 0;
    if (block) {
      const limit = topLimit();
      const rect = block.getBoundingClientRect();
      if (rect.top < limit && rect.height > 0) {
        share = (limit - rect.top) / rect.height;
      } else {
        offset = rect.top - limit;
      }
    }
    change();
    if (block) {
      const rect = block.getBoundingClientRect();
      const target = share === null ? rect.top - offset : rect.top + share * rect.height;
      window.scrollBy({ top: target - topLimit(), behavior: "instant" });
    }
  }

  function setupSettings() {
    // `shelfgaugeReader` comes from theme.js (a global of a classic script).
    if (typeof shelfgaugeReader === "undefined") {
      return;
    }
    const settings = shelfgaugeReader;
    const root = document.documentElement;
    const panel = document.getElementById("reader-settings");
    const form = panel && panel.querySelector("form");
    const settingsButton = document.querySelector(".settings-button");
    const focusButton = document.querySelector(".focus-button");
    // The settings with steps (the panel's − and + buttons): their values in order.
    const steps = {};
    for (const name of ["size", "leading", "width"]) {
      steps[name] = [...settings.OPTIONS[name]].sort((a, b) => Number(a) - Number(b));
    }
    const defaultSize = settings.OPTIONS.size[0];
    let closedAt = 0;
    let peekByMouse = false;
    // Counts font choices (see the form's `change`).
    let fontChoice = 0;
    // The chosen bundled font's other faces, for reading offline in the hub.
    loadFont(bundledFamily(getComputedStyle(root).getPropertyValue("--reader-font")));

    const focused = () => root.classList.contains("reading-focus");
    // A phone-sized screen is always in focus mode (theme.js).
    const phone = () => settings.phone.matches;
    // The Aa panel is open, or the search field typed in: the top bar they hang from
    // stays.
    const panelOpen = () =>
      (Boolean(panel) && panel.matches(":popover-open")) ||
      (document.activeElement instanceof Element && document.activeElement.matches(".find-input"));

    function sync() {
      if (focusButton) {
        focusButton.setAttribute("aria-pressed", String(focused()));
      }
      // Another text size, width or focus mode moves the lines at the bottom edge.
      coverCut();
      if (!form) {
        return;
      }
      const current = settings.current();
      current.theme = settings.choice();
      for (const [name, value] of Object.entries(current)) {
        for (const input of form.querySelectorAll(`input[name="${name}"]`)) {
          input.checked = input.value === value;
        }
      }
      // The font menu, drawn in the chosen font.
      const fontMenu = form.querySelector('select[name="font"]');
      if (fontMenu) {
        if (fontMenu.value !== current.font) {
          fontMenu.value = current.font;
        }
        fontMenu.className = `font-select font-${current.font}`;
      }
      form.elements.focus.checked = focused();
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
      syncTheme();
    }

    // Custom in the Day and Night menus: taken out of the menu of the other scheme
    // (`hidden` on an option is ignored by iOS Safari), put back when it fits.
    const customOptions = {};
    // A restart takes the menus as the page has them: Custom back in (the last one).
    onAbort(() => {
      for (const [name, custom] of Object.entries(customOptions)) {
        const select = form.querySelector(`select[name="${name}"]`);
        if (custom && !custom.parentNode && select) {
          select.append(custom);
        }
      }
    });

    // The theme's extra rows (theme.js): Auto's day and night themes while Auto is
    // chosen, Custom's two colors while Custom is shown (chosen, or Auto's side); the
    // circles of Auto and Custom in their colors.
    function syncTheme() {
      const data = root.dataset;
      const palette = typeof shelfgaugePalette === "undefined" ? null : shelfgaugePalette;
      const derived = palette && data.cbg ? palette.derive(data.cbg, data.caccent) : null;
      const scheme = settings.customScheme();
      // CSSOM on the form, inherited by every circle (the CSP allows no style
      // attributes).
      if (derived) {
        form.style.setProperty(
          "--swatch-custom",
          `radial-gradient(circle, ${derived.accent} 0 32%, ${derived.bg} 35%)`,
        );
      } else {
        form.style.removeProperty("--swatch-custom");
      }
      const pairSet = form.querySelector(".theme-pair");
      if (pairSet) {
        pairSet.hidden = settings.choice() !== "";
        const backgrounds = [];
        const notes = [];
        for (const [name, allowed] of Object.entries(settings.AUTO)) {
          const value = allowed.includes(data[name]) ? data[name] : allowed[0];
          const side = name === "tdark" ? "dark" : "light";
          const select = pairSet.querySelector(`select[name="${name}"]`);
          if (!(name in customOptions)) {
            customOptions[name] = select.querySelector('option[value="custom"]');
          }
          // Custom on the side of its scheme (or where it was chosen).
          const custom = customOptions[name];
          const offered = scheme === side || value === "custom";
          if (custom && offered && !custom.parentNode) {
            select.append(custom);
          } else if (custom && !offered && custom.parentNode) {
            custom.remove();
          }
          if (select.value !== value) {
            select.value = value;
          }
          if (value === "custom" && scheme && scheme !== side) {
            notes.push(
              `Custom is ${scheme} now, so ${side === "dark" ? "the night shows Dark" : "the day shows Light"}.`,
            );
          }
          const circle = form.querySelector(`.swatch-row .swatch-${value} span`);
          backgrounds.push(
            value === "custom" && derived
              ? derived.bg
              : circle
                ? getComputedStyle(circle).backgroundColor
                : side === "dark" ? "#0d1117" : "#ffffff",
          );
        }
        // Auto's other side for now (a second tap on Auto, theme.js flipAuto).
        const dark = window.matchMedia("(prefers-color-scheme: dark)").matches;
        const [systemSide, otherSide] = dark ? ["night", "day"] : ["day", "night"];
        notes.push(
          settings.autoFlipped()
            ? `The ${otherSide}'s theme for now: tap Auto again for the ${systemSide}'s.`
            : `Tap Auto again for the ${otherSide}'s theme for now.`,
        );
        form.style.setProperty(
          "--swatch-auto",
          `linear-gradient(135deg, ${backgrounds[0]} 50%, ${backgrounds[1]} 50%)`,
        );
        const note = pairSet.querySelector(".pair-note");
        note.textContent = notes.join(" ");
        note.hidden = notes.length === 0;
      }
      const colorSet = form.querySelector(".theme-colors");
      if (colorSet) {
        const shown = settings.custom();
        colorSet.hidden = !shown;
        if (shown) {
          const given = { cbg: data.cbg || shown.bg, caccent: data.caccent || shown.accent };
          for (const [name, value] of Object.entries(given)) {
            const input = colorSet.querySelector(`input[name="${name}"]`);
            // Not while the picker is moved: it would fight the pointer.
            if (input.value !== value) {
              input.value = value;
            }
          }
          const notes = [];
          for (const [what, label, used] of [
            ["background", "background", shown.bg],
            ["accent", "accent", shown.accent],
          ]) {
            if (shown.notes.includes(what)) {
              const before = palette.luminance(what === "background" ? given.cbg : given.caccent);
              const way = palette.luminance(used) > before ? "lighter" : "darker";
              notes.push(`The ${label} is shown ${way}, for contrast.`);
            }
          }
          const note = colorSet.querySelector(".colors-note");
          note.textContent = notes.join(" ");
          note.hidden = notes.length === 0;
        }
      }
    }

    function update(name, value) {
      keepPlace(() => {
        const current = settings.current();
        current[name] = value;
        settings.save(current);
      });
      sync();
      updateStatus();
    }

    // The next (`delta` 1) or previous (-1) step of setting `name`.
    function step(name, delta) {
      const list = steps[name];
      const index = list.indexOf(settings.current()[name]) + delta;
      if (index >= 0 && index < list.length) {
        update(name, list[index]);
      }
    }

    function peek(on) {
      root.classList.toggle("topbar-peek", on);
      if (!on) {
        peekByMouse = false;
      }
    }

    // Focus mode on a page that fits the window: nothing to scroll, so the top bar
    // stays. Measured without the room the class itself adds above the text.
    function updateFits() {
      const bar = document.querySelector(".topbar");
      const barHeight = bar ? bar.getBoundingClientRect().height : 0;
      const fits = root.classList.contains("page-fits");
      // The body, not <html>: the root is never shorter than the window.
      const content = document.body.scrollHeight - (fits ? barHeight : 0);
      const view = window.visualViewport ? window.visualViewport.height : window.innerHeight;
      root.classList.toggle("page-fits", focused() && content + barHeight <= view + 1);
    }

    function setFocus(on) {
      if (phone()) {
        sync();
        return;
      }
      keepPlace(() => settings.setFocus(on));
      updateFits();
      // Toggled from the open panel: the top bar it hangs from stays.
      peek(panelOpen());
      sync();
      updateStatus();
    }

    leaveFocus = () => {
      if (focused()) {
        setFocus(false);
      }
    };
    // A tap in the middle of the text (setupPaging) shows or hides the top bar; a page
    // turn hides it.
    toggleBar = () => {
      if (focused() && !panelOpen()) {
        peek(!root.classList.contains("topbar-peek"));
      }
    };
    hideBar = () => {
      if (focused() && !panelOpen() && !document.body.classList.contains("sidebar-shown")) {
        peek(false);
      }
    };
    if (focusButton) {
      focusButton.hidden = false;
      focusButton.addEventListener("click", () => setFocus(!focused()), { signal });
    }
    // The panel needs the Popover API; without it (the panel would show inline) only
    // the keys work.
    if (panel && !("showPopover" in panel)) {
      panel.remove();
    } else if (form && settingsButton) {
      settingsButton.hidden = false;
      form.addEventListener("submit", (event) => event.preventDefault(), { signal });
      // Page turns, and so their setting, only on touch screens.
      const turnField = form.querySelector(".setting.turn");
      if (turnField) {
        const offer = () => {
          turnField.hidden = !coarse.matches;
        };
        offer();
        coarse.addEventListener("change", offer, { signal });
      }
      form.addEventListener("change", (event) => {
        const input = event.target;
        if (input.name === "theme") {
          // app.js: saves it to the profile and updates the top-bar select.
          applyTheme(input.value);
        } else if (input.name in settings.AUTO) {
          settings.setAuto({ [input.name]: input.value });
          syncTheme();
        } else if (input.type === "color") {
          settings.setColors({ [input.name]: input.value });
          syncTheme();
        } else if (input.name === "focus") {
          setFocus(input.checked);
        } else if (input.type === "checkbox") {
          update(input.name, input.checked ? "on" : "off");
        } else if (input.name === "font") {
          // A bundled font first, so the place is kept against its own line breaks; a
          // later choice (or Defaults) wins over one still waiting.
          const choice = ++fontChoice;
          // The option's class gives its font family (reader.css).
          const option = input.selectedOptions && input.selectedOptions[0];
          const family = option && bundledFamily(getComputedStyle(option).fontFamily);
          if (!family) {
            update("font", input.value);
          } else {
            loadFont(family).then(() => {
              if (choice === fontChoice) {
                update("font", input.value);
              }
            });
          }
        } else if (input.name in settings.OPTIONS) {
          update(input.name, input.value);
        }
      }, { signal });
      // A color picker applies while it is moved; theme.js saves after a pause.
      form.addEventListener("input", (event) => {
        if (event.target.type === "color") {
          settings.setColors({ [event.target.name]: event.target.value });
          syncTheme();
        }
      }, { signal });
      form.addEventListener("click", (event) => {
        // A tap on Auto while it is chosen (a checked radio gives no change): the other
        // side's theme for now, or the system's again.
        const input = event.target;
        if (
          input instanceof HTMLInputElement &&
          input.name === "theme" &&
          input.value === "" &&
          settings.choice() === ""
        ) {
          settings.flipAuto();
          syncTheme();
          return;
        }
        const button = event.target.closest("[data-step]");
        if (button) {
          step(button.closest(".stepper").dataset.name, Number(button.dataset.step));
        } else if (event.target.closest(".settings-reset")) {
          fontChoice += 1;
          keepPlace(() => settings.save({}));
          sync();
          updateStatus();
        }
      }, { signal });
      panel.addEventListener("toggle", (event) => {
        if (event.newState === "open") {
          sync();
        } else {
          closedAt = Date.now();
        }
        // Keep the top bar (and the button the panel hangs from) in focus mode.
        peek(event.newState === "open");
      }, { signal });
      document.addEventListener("shelfgauge:theme", sync, { signal });
    }
    sync();
    // Late images, another text size or a turned phone change whether the page fits.
    updateFits();
    window.addEventListener("resize", updateFits, { signal });
    if ("ResizeObserver" in window) {
      new ResizeObserver(updateFits).observe(article);
    }

    // A turned phone or a resized window may enter or leave the phone-sized screen.
    settings.phone.addEventListener("change", () => {
      updateFits();
      peek(panelOpen());
      sync();
      updateStatus();
    }, { signal });

    // On a wide screen the sidebar toggle leaves focus mode; it goes on to show the
    // sidebar only when the sidebar is hidden (app.js handles that click). On a phone
    // the sidebar opens over the text in focus mode.
    document.addEventListener("click", (event) => {
      if (!focused() || phone() || !event.target.closest(".sidebar-toggle")) {
        return;
      }
      setFocus(false);
      const toggle = document.querySelector(".sidebar-toggle");
      if (toggle.getAttribute("aria-expanded") === "true") {
        event.stopPropagation();
      }
    }, { capture: true, signal });

    // On a phone a jump from the open sidebar (contents, bookmarks, quotes, search
    // results) closes it, so the text is seen at once. Runs after the handlers of the
    // links themselves (a bubbling listener on the document).
    document.addEventListener("click", (event) => {
      const link = event.target.closest(".sidebar a[href]");
      if (
        !phone() ||
        !link ||
        link.closest(".reader-tabs") ||
        !document.body.classList.contains("sidebar-shown")
      ) {
        return;
      }
      document.body.classList.remove("sidebar-shown");
      const toggle = document.querySelector(".sidebar-toggle");
      if (toggle) {
        toggle.setAttribute("aria-expanded", "false");
      }
    }, { signal });

    // Focus mode: the top bar comes back on scroll up and at the top edge, when the
    // reader scrolls. The browser moves the page too: at the end of a part when the
    // window gets taller (its own bar about the network gone), or when the text above
    // the window gets shorter.
    let handUntil = 0;
    for (const type of ["touchmove", "wheel", "keydown", "mousedown"]) {
      window.addEventListener(type, () => {
        handUntil = Date.now() + HAND_SCROLL_MS;
      }, { capture: true, passive: true, signal });
    }
    let lastY = window.scrollY;
    window.addEventListener("scroll", () => {
      const y = window.scrollY;
      const delta = y - lastY;
      const byHand = Date.now() < handUntil;
      if (byHand) {
        handUntil = Date.now() + HAND_SCROLL_MS;
      }
      // A page turn, or a selection being made (the reader holds still).
      if (Date.now() < pageTurnUntil || selecting()) {
        lastY = y;
        return;
      }
      if (!focused() || panelOpen() || (Math.abs(delta) < 8 && y > 0)) {
        return;
      }
      lastY = y;
      const back = delta < 0 || y <= 0;
      if (byHand || !back) {
        peek(back);
      }
    }, { passive: true, signal });
    document.addEventListener("mousemove", (event) => {
      if (!focused() || panelOpen() || selecting()) {
        return;
      }
      if (event.clientY <= 6) {
        peek(true);
        peekByMouse = true;
      } else if (peekByMouse) {
        const top = document.querySelector(".topbar");
        if (top && event.clientY > top.getBoundingClientRect().bottom + 48) {
          peek(false);
        }
      }
    }, { signal });

    document.addEventListener("keydown", (event) => {
      if (event.ctrlKey || event.metaKey || event.altKey) {
        return;
      }
      const target = event.target;
      const typing =
        target instanceof HTMLInputElement && !["radio", "checkbox"].includes(target.type)
        || target instanceof HTMLTextAreaElement
        || target instanceof HTMLSelectElement
        || (target instanceof HTMLElement && target.isContentEditable);
      if (typing) {
        return;
      }
      switch (event.key) {
        case "Escape":
          // An open panel or mark popup closes first (the panel may already have
          // closed itself on this key), then the search, then focus mode.
          if (
            !panelOpen() &&
            Date.now() - closedAt > 100 &&
            !document.querySelector(".mark-popup") &&
            !clearFind() &&
            focused()
          ) {
            setFocus(false);
          }
          break;
        case "f":
          event.preventDefault();
          setFocus(!focused());
          break;
        case "-":
          event.preventDefault();
          step("size", -1);
          break;
        case "=":
        case "+":
          event.preventDefault();
          step("size", 1);
          break;
        case "0":
          event.preventDefault();
          update("size", defaultSize);
          break;
        default:
      }
    }, { signal });
  }

  // ---------- Status line ----------

  // Focus mode's running head and status line: the current chapter in the running head
  // (the last title above the block at the top of the screen), the reading progress in
  // the status line. The server gives the progress at the start of this part and of the
  // next one (in ten-thousandths of the main text); in between it grows with the main
  // text (notes excluded) above that block, so it matches the book card's figure.
  //
  // The track before the figure shows the whole book: chapter ticks (from the server),
  // bookmark ticks (from the Bookmarks list, so they follow its changes), the read part
  // and the current position. A click jumps to that place: within this part by
  // scrolling to the block (a fragment link, so Back returns), elsewhere through
  // `?progress=`. On a touch screen the first tap only shows the place. A part of notes
  // only comes after the main text: 100 %.
  const SCALE = 10000;
  // Page counts of the parts read, per book and layout (localStorage), for the newest
  // books and layouts.
  const PAGES_KEY = "shelfgauge-pages";
  const PAGES_BOOKS = 50;
  const PAGES_LAYOUTS = 4;
  // Parts shorter than this (1 % of the main text) do not set the density of the rest.
  const PAGES_MIN_SHARE = SCALE / 100;
  let updateStatus = () => {};
  let drawBookmarks = () => {};

  function setupStatus() {
    const line = document.querySelector(".status-line");
    if (!line) {
      return;
    }
    // The running head shows the chapter, so the track keeps its length.
    const chapter = document.querySelector(".running-title");
    // Where no title is above the top block: the server's title in effect at the part
    // start (or the authors and the book title).
    const startTitle = chapter ? chapter.textContent : "";
    const progress = line.querySelector(".status-progress");
    const start = Number(article.dataset.progressStart);
    const end = Number(article.dataset.progressEnd);
    const hasProgress = "progressStart" in article.dataset && end >= start;
    // Not the book's own title (the main body's): the running head shows the authors
    // and the title instead.
    const titles = Array.from(text.querySelectorAll(".title")).filter(
      (title) => !title.matches(".body:not(.notes) > .title"),
    );
    const track = line.querySelector(".track");
    let before = null;
    let total = 0;
    let frame = 0;
    let fill = null;
    let point = null;

    // The last leaf block of the main text in the part.
    let lastMain = null;

    // Characters of the main text before each leaf block of the part (built lazily).
    function counts() {
      if (!before) {
        before = new Map();
        for (const leaf of leaves()) {
          if (!leaf.closest(".notes")) {
            before.set(leaf, total);
            total += leaf.textContent.length;
            lastMain = leaf;
          }
        }
      }
      return before;
    }

    function titleText(title) {
      const lines = Array.from(title.querySelectorAll("p"), (p) => p.textContent.trim());
      return (lines.length ? lines.filter(Boolean).join(". ") : title.textContent.trim());
    }

    function render() {
      frame = 0;
      if (!document.documentElement.classList.contains("reading-focus")) {
        return;
      }
      const block = topBlock();
      if (!block) {
        return;
      }
      let current = null;
      for (const title of titles) {
        const above =
          title === block ||
          title.contains(block) ||
          title.compareDocumentPosition(block) & Node.DOCUMENT_POSITION_FOLLOWING;
        if (!above) {
          break;
        }
        current = title;
      }
      if (chapter) {
        const title = current ? titleText(current) : startTitle;
        if (chapter.textContent !== title) {
          chapter.textContent = title;
        }
      }
      const value = hasProgress ? shareAt(block) : SCALE;
      if (value !== null) {
        progress.textContent = `${Math.min(Math.floor(value / 100), 100)} %`;
        if (point) {
          point.hidden = false;
          place(point, value);
          fill.style.width = `${value / 100}%`;
        }
      }
      showPages(value);
    }

    // ---------- Page numbers ----------

    // While the top bar is shown, the status line shows page numbers instead of the
    // track and the figure (reader.css), centered: "245 / 1250, 1 / 34", the page of
    // the book and of the chapter (the chapters of the track's ticks; none in a book
    // without them).
    // A page is a turn (`turnPage`): the readable height below the running head less
    // a line. Pages of this part are counted from the layout. Those of the rest of
    // the book are estimated: the parts read before (with the same layout) are kept
    // on the device with their page counts, the others get the mean density of
    // those. So the numbers go on from part to part as they are read.
    const pagesLine = document.createElement("span");
    pagesLine.className = "status-pages";
    line.querySelector(".bar").append(pagesLine);
    onAbort(() => pagesLine.remove());
    const ticks = track
      ? Array.from(track.querySelectorAll(".tick.chapter"), (tick) => ({
        at: Number(tick.dataset.at),
        title: tick.dataset.title || "",
      }))
      : [];
    const bookKey = (track && track.dataset.href) || window.location.pathname;
    let stored = null;

    // The layout pages depend on.
    function layoutKey(step) {
      const style = getComputedStyle(text);
      const width = Math.round(text.getBoundingClientRect().width);
      return `${Math.round(step)}|${width}|${style.fontFamily}|${style.fontSize}|${style.lineHeight}`;
    }

    // The parts of this book with page counts for `layout`, this one (`pages`) included,
    // as `[start, end, pages]` in book order; saved when it changes.
    function partPagesList(layout, pages) {
      if (stored && stored.layout === layout && stored.pages === pages) {
        return stored.list;
      }
      let all = {};
      try {
        all = JSON.parse(localStorage.getItem(PAGES_KEY) || "{}") || {};
      } catch (e) {
        all = {};
      }
      const time = Date.now();
      const book = all[bookKey] || { layouts: {} };
      const entry = book.layouts[layout] || { parts: {} };
      for (const key of Object.keys(entry.parts)) {
        const [s, e] = key.split("-").map(Number);
        // Another split of the book: its parts over this one go.
        if (s < end && e > start) {
          delete entry.parts[key];
        }
      }
      entry.parts[`${start}-${end}`] = pages;
      entry.time = time;
      book.layouts[layout] = entry;
      book.time = time;
      book.layouts = newest(book.layouts, PAGES_LAYOUTS);
      all[bookKey] = book;
      all = newest(all, PAGES_BOOKS);
      try {
        localStorage.setItem(PAGES_KEY, JSON.stringify(all));
      } catch (e) {
        // Without storage only this part is counted.
      }
      const list = Object.entries(entry.parts)
        .map(([key, count]) => [...key.split("-").map(Number), Number(count)])
        .filter(([s, e, count]) => e > s && count > 0)
        .sort((a, b) => a[0] - b[0]);
      stored = { layout, pages, list };
      return list;
    }

    // The `limit` entries of `map` with the latest `time`.
    function newest(map, limit) {
      const entries = Object.entries(map);
      if (entries.length <= limit) {
        return map;
      }
      entries.sort((a, b) => (b[1].time || 0) - (a[1].time || 0));
      return Object.fromEntries(entries.slice(0, limit));
    }

    // Pages per share of the parts counted, for the rest of the book. Short parts
    // (front matter: a title page, a dedication) are sparse and would make the book
    // look several times longer: only parts of at least `PAGES_MIN_SHARE` count once
    // there is one.
    function meanDensity(list) {
      const large = list.filter(([s, e]) => e - s >= PAGES_MIN_SHARE);
      const used = large.length ? large : list;
      const shares = used.reduce((sum, [s, e]) => sum + e - s, 0);
      return used.reduce((sum, [, , count]) => sum + count, 0) / shares;
    }

    // The pages before `share` of the book: those of the counted parts, the mean
    // density of them elsewhere.
    function pagesTo(share, list, density) {
      let pages = 0;
      let covered = 0;
      for (const [s, e, count] of list) {
        if (e <= share) {
          pages += count;
          covered += e - s;
        } else if (s < share) {
          pages += (count * (share - s)) / (e - s);
          covered += share - s;
        }
      }
      return pages + density * Math.max(share - covered, 0);
    }

    // The leaf before the title of each chapter (tick) in this part, by tick index
    // (null for a chapter at the very start of the main text here); built once.
    let chapterLeaves = null;

    // The title of chapter `tick` in this part: the title at its share of the text, its
    // title text preferred (shares are rounded); else the block there.
    function chapterElement(tick) {
      const map = counts();
      let found = null;
      let best = Infinity;
      for (const title of titles) {
        const leaf = Array.from(title.querySelectorAll("[id]")).find((el) => map.has(el));
        if (!leaf) {
          continue;
        }
        const at = start + ((end - start) * map.get(leaf)) / total;
        const distance = Math.abs(at - tick.at) - (titleText(title) === tick.title ? 1 : 0);
        if (Math.abs(at - tick.at) <= 2 && distance < best) {
          best = distance;
          found = title;
        }
      }
      return found || blockAt(tick.at);
    }

    function partChapters() {
      if (!chapterLeaves) {
        chapterLeaves = new Map();
        const map = counts();
        const main = leaves().filter((leaf) => map.has(leaf));
        ticks.forEach((tick, index) => {
          if (tick.at < start || tick.at >= end) {
            return;
          }
          const el = chapterElement(tick);
          const leaf = el && (map.has(el) ? el : main.find((l) => el.contains(l)));
          const at = leaf ? main.indexOf(leaf) : -1;
          if (at >= 0) {
            chapterLeaves.set(index, at > 0 ? main[at - 1] : null);
          }
        });
      }
      return chapterLeaves;
    }

    function showPages(value) {
      const label = value === null || !(end > start) || !total ? "" : pageLabel();
      if (pagesLine.textContent !== label) {
        pagesLine.textContent = label;
      }
      line.classList.toggle("has-pages", label !== "");
    }

    function pageLabel() {
      const top = readingTop();
      const bottom = bottomLimit();
      const lineHeight = parseFloat(getComputedStyle(text).lineHeight) || 24;
      const step = bottom - top - lineHeight;
      if (!(step > lineHeight)) {
        return "";
      }
      counts();
      const scroll = window.scrollY;
      // The scroll that brings the end of the main text to the bottom edge.
      const maxScroll = document.documentElement.scrollHeight - window.innerHeight;
      const mainEnd = lastMain
        ? Math.min(lastMain.getBoundingClientRect().bottom + scroll - bottom, maxScroll)
        : maxScroll;
      const partPages = mainEnd > 2 ? 1 + Math.ceil((mainEnd - 2) / step) : 1;
      // The page of this part (0-based) showing document height `y` at the top, as
      // turns from the top of the part reach it.
      const here =
        scroll >= mainEnd - 2
          ? partPages - 1
          : Math.min(Math.max(Math.floor(scroll / step + 0.05), 0), partPages - 1);

      const list = partPagesList(layoutKey(step), partPages);
      const density = meanDensity(list);
      const first = Math.round(pagesTo(start, list, density));
      const totalPages = Math.max(Math.round(pagesTo(SCALE, list, density)), first + partPages);
      const page = first + here;
      const label = `${page + 1} / ${totalPages}`;
      if (!ticks.length) {
        return label;
      }

      // The first page of each chapter (0-based, in the book): in this part the first
      // one with its title as the top block (the leaf before it is above the top
      // edge), elsewhere the estimate. Chapters in this part without a title found
      // are left out.
      const found = partChapters();
      const firstPage = (index) => {
        const tick = ticks[index];
        if (tick.at < start) {
          return Math.min(Math.round(pagesTo(tick.at, list, density)), first);
        }
        if (tick.at >= end) {
          return tick.at === end
            ? first + partPages
            : Math.max(Math.round(pagesTo(tick.at, list, density)), first + partPages);
        }
        const leaf = found.get(index);
        if (!leaf) {
          return first;
        }
        const y = leaf.getBoundingClientRect().bottom + scroll;
        return first + Math.min(Math.max(Math.ceil((y - top) / step - 0.05), 0), partPages - 1);
      };
      const known = ticks
        .map((tick, index) => index)
        .filter((index) => ticks[index].at < start || ticks[index].at >= end || found.has(index));
      // The chapter: the last one starting at or before this page.
      let current = -1;
      let starts = 0;
      for (let i = 0; i < known.length; i += 1) {
        const at = firstPage(known[i]);
        if (at > page || ticks[known[i]].at >= end) {
          break;
        }
        current = i;
        starts = at;
      }
      if (current < 0) {
        return label;
      }
      const next = current + 1 < known.length ? firstPage(known[current + 1]) : totalPages;
      const last = Math.max(next - 1, page);
      // A chapter that is the whole book (one titled section) would repeat its pages.
      if (starts === 0 && last === totalPages - 1) {
        return label;
      }
      return `${label}, ${page - starts + 1} / ${last - starts + 1}`;
    }

    // The reading progress at `block`, or null outside the main text.
    function shareAt(block) {
      if (!hasProgress || !block) {
        return null;
      }
      const map = counts();
      const atEnd =
        window.scrollY + window.innerHeight >= document.documentElement.scrollHeight - 2;
      if (atEnd) {
        return end;
      }
      if (map.has(block) && total > 0) {
        return start + ((end - start) * map.get(block)) / total;
      }
      return null;
    }

    // CSSOM, not a style attribute: allowed by the CSP.
    function place(el, at) {
      el.style.left = `${Math.min(Math.max(at, 0), SCALE) / 100}%`;
    }

    function mark(className) {
      const el = document.createElement("i");
      el.className = className;
      track.append(el);
      return el;
    }

    // The main-text block at `share` of this part's range (the last one starting at
    // or before it).
    function blockAt(share) {
      const map = counts();
      const target = ((share - start) / (end - start)) * total;
      let found = null;
      for (const [leaf, chars] of map) {
        if (chars > target) {
          break;
        }
        found = leaf;
      }
      return found;
    }

    function jump(share) {
      const here = hasProgress && end > start && share >= start && (share < end || end === SCALE);
      const block = here && blockAt(share);
      if (!block) {
        go(`${track.dataset.href}?progress=${share}`);
      } else if (window.location.hash === `#${block.id}`) {
        block.scrollIntoView();
      } else {
        window.location.hash = block.id;
      }
    }

    function setupTrack() {
      track.hidden = false;
      const chapters = Array.from(track.querySelectorAll(".tick.chapter"));
      for (const tick of chapters) {
        place(tick, Number(tick.dataset.at));
      }
      fill = mark("fill");
      point = mark("point");
      point.hidden = true;
      const ghost = mark("ghost");
      const tip = mark("tip");
      ghost.hidden = true;
      tip.hidden = true;

      drawBookmarks = () => {
        for (const tick of track.querySelectorAll(".tick.bookmark")) {
          tick.remove();
        }
        for (const item of document.querySelectorAll("#tab-bookmarks li[data-progress]")) {
          place(mark("tick bookmark"), Number(item.dataset.progress));
        }
      };
      drawBookmarks();

      const shareAt = (event) => {
        const rect = track.getBoundingClientRect();
        const x = Math.min(Math.max((event.clientX - rect.left) / rect.width, 0), 1);
        return Math.round(x * SCALE);
      };
      const chapterAt = (share) => {
        let title = "";
        for (const tick of chapters) {
          if (Number(tick.dataset.at) > share) {
            break;
          }
          title = tick.dataset.title;
        }
        return title;
      };
      const show = (share) => {
        ghost.hidden = false;
        place(ghost, share);
        const title = chapterAt(share);
        tip.textContent = `${Math.floor(share / 100)} %${title ? ` · ${title}` : ""}`;
        tip.hidden = false;
        // Keep the tip within the track's width (centered on the place otherwise).
        const width = track.getBoundingClientRect().width;
        const half = tip.getBoundingClientRect().width / 2;
        const x = Math.min(Math.max((share / SCALE) * width, half), Math.max(width - half, half));
        tip.style.left = `${x}px`;
      };
      const hide = () => {
        ghost.hidden = true;
        tip.hidden = true;
      };

      let pointerType = "mouse";
      let armed = null;
      track.addEventListener("pointerdown", (event) => {
        pointerType = event.pointerType;
      }, { signal });
      track.addEventListener("pointermove", (event) => {
        if (event.pointerType === "mouse") {
          show(shareAt(event));
        }
      }, { signal });
      track.addEventListener("pointerleave", (event) => {
        if (event.pointerType === "mouse") {
          hide();
        }
      }, { signal });
      track.addEventListener("click", (event) => {
        let share = shareAt(event);
        if (pointerType !== "mouse") {
          // Touch: the first tap shows the place, a second one near it goes there.
          if (armed === null || Math.abs(share - armed) > 300) {
            armed = share;
            show(share);
            return;
          }
          share = armed;
        }
        armed = null;
        hide();
        jump(share);
      }, { signal });
      document.addEventListener("pointerdown", (event) => {
        if (armed !== null && !track.contains(event.target)) {
          armed = null;
          hide();
        }
      }, { signal });
    }

    if (track) {
      setupTrack();
    }
    updateStatus = render;
    const schedule = () => {
      if (!frame) {
        frame = requestAnimationFrame(render);
      }
    };
    window.addEventListener("scroll", schedule, { passive: true, signal });
    window.addEventListener("resize", schedule, { signal });
    render();
  }

  // ---------- Keeping the screen on ----------

  // While the reader reads (turns pages, scrolls, taps, presses keys), the screen
  // stays on through the Screen Wake Lock API, until the minutes of the `awake` reader
  // setting (10 by default) pass without any of that; then the system's own screen
  // timeout applies again. The browser releases the lock itself while the page is
  // hidden; it is taken again when the page is shown. The API exists only in a secure
  // context (HTTPS or localhost): elsewhere the setting is shown disabled.
  function setupWakeLock() {
    const root = document.documentElement;
    const panel = document.getElementById("reader-settings");
    const field = panel && panel.querySelector(".setting.awake");
    if (!("wakeLock" in navigator)) {
      if (field) {
        field.disabled = true;
        const note = field.querySelector(".setting-note");
        if (note) {
          note.hidden = false;
        }
      }
      return;
    }
    let lock = null;
    let pending = false;
    // Set while the lock is wanted: it releases the lock once the reader is idle.
    let idle = null;
    let lastActive = 0;

    function minutes() {
      const value = root.dataset.rawake || "10";
      return value === "off" ? 0 : Number(value) || 0;
    }

    function release() {
      clearTimeout(idle);
      idle = null;
      if (lock) {
        const sentinel = lock;
        lock = null;
        sentinel.release().catch(() => {});
      }
    }

    function acquire() {
      if (lock || pending || document.visibilityState !== "visible") {
        return;
      }
      pending = true;
      navigator.wakeLock.request("screen").then(
        (sentinel) => {
          pending = false;
          if (idle === null || document.visibilityState !== "visible") {
            // Idle, switched off or hidden in the meantime.
            sentinel.release().catch(() => {});
            return;
          }
          lock = sentinel;
          sentinel.addEventListener("release", () => {
            if (lock === sentinel) {
              lock = null;
            }
          }, { signal });
        },
        () => {
          // Refused (a battery saver, say): tried again on the next activity.
          pending = false;
        },
      );
    }

    // The reader is active: the idle time starts over (at most every few seconds, as
    // scrolling fires often), and the lock is taken unless it is held.
    function active(now) {
      const time = Date.now();
      if (!now && time - lastActive < WAKE_STEP_MS) {
        return;
      }
      lastActive = time;
      const m = minutes();
      if (!m) {
        release();
        return;
      }
      clearTimeout(idle);
      idle = setTimeout(release, m * 60000);
      acquire();
    }

    const onActivity = () => active(false);
    window.addEventListener("scroll", onActivity, { passive: true, signal });
    window.addEventListener("pointerdown", onActivity, { passive: true, signal });
    window.addEventListener("keydown", onActivity, { signal });
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible") {
        active(true);
      } else {
        release();
      }
    }, { signal });
    // Another value in the panel, or its Defaults.
    new MutationObserver(() => active(true)).observe(root, {
      attributes: true,
      attributeFilter: ["data-rawake"],
    });
    onAbort(release);
    // Opening the book counts as activity.
    active(true);
  }

  setupStatus();
  setupSettings();
  setupSidebar();
  setupFind();
  setupContents();
  setupMarks();
  setupBookmarks();
  setupPosition();
  setupPaging();
  setupCut();
  setupScrollLine();
  setupNotes();
  setupWakeLock();
  highlight();
  // A restart: what this start added to the page outside the text goes.
  onAbort(() => {
    if (turnTransition) {
      const turn = turnTransition;
      turnTransition = null;
      turn.settle();
      turn.transition.skipTransition();
    }
    endShutter();
    hidePopup();
    noteRef = null;
    closeNote();
    for (const added of document.querySelectorAll(".reader-toast, .turn-line, .page-cut, .page-cut-top")) {
      added.remove();
    }
    if (canHighlight) {
      for (const name of ["sg-mark", "sg-pending", "sg-find", "sg-find-current"]) {
        CSS.highlights.delete(name);
      }
    }
    document.documentElement.classList.remove("topbar-peek", "sg-uncovered", "sg-cut-top");
  });
  // The hub's reader app has new lists (marks synced from another device).
  document.addEventListener("shelfgauge:lists", () => {
    refreshLists().catch((e) => console.error(e));
  }, { signal });
}

// Started by assets/parts.js, once per part shown.
window.shelfgaugeReader = { start: shelfgaugeReaderStart };
