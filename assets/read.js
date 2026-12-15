// shelfgauge: the library's reading view (V3 Phase 53.5). Starts reader.js on the part
// the server rendered and gives the way between parts (assets/parts.js) its provider:
// another part is the page of its address, fetched as the browser would load it and
// taken apart. No route or format of its own: without scripts, in a new tab or after a
// failure the same address is loaded as a page. The hub's reader app has its own
// provider (assets/hub/hub.js).
"use strict";

(() => {
  if (!document.querySelector("article.reader .text")) {
    return;
  }

  /** The element in this page and in `doc`; a page without it is another kind of page. */
  function pair(doc, selector) {
    const here = document.querySelector(selector);
    const there = doc.querySelector(selector);
    if (!here || !there) {
      throw new Error(`not the same page: ${selector}`);
    }
    return [here, there];
  }

  function fillText(doc, selector) {
    const [here, there] = pair(doc, selector);
    here.textContent = there.textContent;
  }

  function fillChildren(doc, selector) {
    const [here, there] = pair(doc, selector);
    here.replaceChildren(...there.childNodes);
  }

  /**
   * What must be the same for a swap: the scripts and styles (their addresses carry
   * their versions: another one after an update of the library) and the profile
   * (switched in another tab). Otherwise the page is loaded.
   */
  function frame(doc) {
    const files = Array.from(doc.querySelectorAll("head script[src], head link[rel='stylesheet']"),
      (e) => e.getAttribute("src") || e.getAttribute("href"));
    const profile = doc.querySelector(".profile-menu .menu-name");
    return JSON.stringify([files, profile ? profile.textContent : ""]);
  }

  /** Fills the reading view with the part of `doc`, the page of another address. */
  function fill(doc) {
    document.title = doc.title;
    const [article, newArticle] = pair(doc, "article.reader");
    // The saved position and the progress (parts.js `resetPart` dropped the old ones).
    Object.assign(article.dataset, newArticle.dataset);
    fillText(doc, ".reader-head .part-title");
    const navs = article.querySelectorAll(".reader-nav");
    newArticle.querySelectorAll(".reader-nav").forEach((nav, i) => navs[i].replaceWith(nav));
    // The library's own HTML, trusted as when the page is loaded.
    fillChildren(doc, "article.reader .text");
    if (document.getElementById("tab-toc") || doc.getElementById("tab-toc")) {
      fillChildren(doc, "#tab-toc");
    }
    // The marks made meanwhile on another device, as a page load shows them. The open
    // tab stays open, so the sidebar keeps its scroll.
    const [lists, newLists] = pair(doc, ".annotation-lists");
    for (const panel of newLists.querySelectorAll(".tab-panel")) {
      panel.classList.toggle("active", Boolean(document.getElementById(panel.id)?.classList.contains("active")));
    }
    lists.replaceWith(newLists);
    // The search of the address (without one `resetPart` has cleared it).
    const [form, newForm] = pair(doc, ".find-form");
    form.dataset.part = newForm.dataset.part;
    const [panel, newPanel] = pair(doc, "#tab-find");
    if (!newPanel.hidden) {
      form.querySelector(".find-input").value = newForm.querySelector(".find-input").value;
      const [tab, newTab] = pair(doc, '.reader-tabs a[data-tab="find"]');
      tab.title = newTab.title;
      tab.setAttribute("aria-label", newTab.title);
      tab.querySelector(".tab-count").textContent = newTab.querySelector(".tab-count").textContent;
      tab.hidden = false;
      panel.hidden = false;
      fillChildren(doc, "#tab-find");
    }
    fillText(doc, ".running-title");
    fillText(doc, ".status-progress");
    // Without what reader.js added to the track.
    fillChildren(doc, ".status-line .track");
  }

  const parts = window.shelfgaugeParts.init({
    samePart() {
      const params = new URLSearchParams(location.search);
      const form = document.querySelector(".find-form");
      const hit = document.querySelector(".find-hits li.current");
      return !params.has("at") && !params.has("progress")
        && (Number(params.get("part")) || 1) === (Number(form.dataset.part) || 1)
        && (params.get("find") || "").trim() === form.querySelector(".find-input").value.trim()
        && (params.get("hit") || "") === (hit ? hit.dataset.hit : "");
    },

    async render({ stop }) {
      let asked;
      let answer;
      let doc;
      do {
        asked = location.href;
        answer = await fetch(asked, { credentials: "same-origin", headers: { Accept: "text/html" } });
        // An error, or a redirect to the sign-in or the profiles: loaded as a page.
        if (!answer.ok || new URL(answer.url).pathname !== location.pathname) {
          throw new Error(`${asked}: ${answer.status} ${answer.url}`);
        }
        doc = new DOMParser().parseFromString(await answer.text(), "text/html");
        // Another part was asked for meanwhile: that one is shown.
      } while (location.href !== asked);
      if (frame(doc) !== frame(document)) {
        throw new Error("the library or the profile has changed");
      }
      stop();
      fill(doc);
      if (answer.redirected) {
        // `?at=` and `?progress=` lead to the part with the block as the fragment,
        // which `fetch` does not tell.
        const params = new URL(asked).searchParams;
        let block = params.get("at");
        if (params.has("progress")) {
          const { dataset } = document.querySelector("article.reader");
          const progress = { start: Number(dataset.progressStart) || 0, end: Number(dataset.progressEnd) || 0 };
          const found = window.shelfgaugeParts.blockAtShare(
            document.querySelector("article.reader .text"), progress, Number(params.get("progress")));
          block = found && found.id;
        }
        const url = new URL(answer.url);
        history.replaceState(history.state, "", `${url.pathname}${url.search}${block ? `#${block}` : ""}`);
      }
    },

    reset() {},
  });
  parts.start();
})();
