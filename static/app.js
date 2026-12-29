// axle web UI: CSRF header for htmx requests, j/k selection, "/" search, filter autosubmit,
// confirmations on destructive forms, lease bars that count down between renders, and the
// Needs you strip's remembered open state.
(function () {
  "use strict";

  function csrfToken() {
    var meta = document.querySelector('meta[name="csrf-token"]');
    return meta ? meta.getAttribute("content") : null;
  }


  // Every htmx request carries the session's CSRF token (required on POSTs).
  document.addEventListener("htmx:configRequest", function (e) {
    var token = csrfToken();
    if (token) e.detail.headers["X-CSRF-Token"] = token;
    // The board's live re-fetch keeps the columns this viewer expanded (data-expanded), and
    // while the filter is in use asks for every card (`all`), so the filter searches all of
    // them rather than the 12 shown.
    if (e.detail.elt && e.detail.elt.id === "columns") {
      var expand = expandedColumns();
      if (searchQuery() !== "") expand.push("all");
      fetchedAll = searchQuery() !== "";
      if (expand.length) e.detail.parameters.expand = expand.join(",");
    }
  });

  function searchQuery() {
    var search = document.getElementById("search");
    return search ? search.value.trim().toLowerCase() : "";
  }
  // The columns expanded on screen (Show more / Show top 12 swap them without reloading),
  // and expanded lanes inside a column (the Open column's Blocked by other tasks lane, whose
  // key is its data-expand-key).
  function expandedColumns() {
    return Array.prototype.map.call(
      document.querySelectorAll(
        "#columns > .column[data-expanded], #columns .lane[data-expand-key][data-expanded]"
      ),
      function (c) { return c.getAttribute("data-expand-key") || c.getAttribute("data-status"); }
    );
  }
  // Detailed / Compact links carry the expansion of the first render; on click, use the
  // expansion on screen instead so switching density keeps what is expanded.
  // The links are not boosted (hx-boost="false"): htmx would request the href it read when
  // it processed the link, not the one rewritten here.
  document.addEventListener("click", function (e) {
    var link = e.target instanceof Element ? e.target.closest("a[data-density-link]") : null;
    if (!link || !document.getElementById("columns")) return;
    var url = new URL(link.href, window.location.href);
    var expand = expandedColumns();
    if (expand.length) url.searchParams.set("expand", expand.join(","));
    else url.searchParams.delete("expand");
    link.href = url.pathname + url.search;
  });
  // Whether the board's columns on screen were fetched uncapped for the filter.
  var fetchedAll = false;
  // Filtering a capped board fetches every card first; clearing the filter caps it again.
  function refetchForSearch() {
    var columns = document.getElementById("columns");
    if (!columns || typeof htmx === "undefined") return;
    var q = searchQuery();
    if (q !== "" && columns.querySelector(".column[data-capped], .lane[data-capped]")) {
      htmx.trigger(columns, "axl:refetch");
    } else if (q === "" && fetchedAll) {
      fetchedAll = false;
      htmx.trigger(columns, "axl:refetch");
    }
  }

  var selectedId = null;

  // j/k move over the items on screen: not ones the filter hid, nor ones inside a collapsed
  // container, such as the rows of the closed Needs you strip (a closed <details>).
  function inClosedDetails(el) {
    for (var d = el.parentElement && el.parentElement.closest("details:not([open])"); d;
         d = d.parentElement && d.parentElement.closest("details:not([open])")) {
      var summary = d.querySelector(":scope > summary");
      if (!summary || !summary.contains(el)) return true;
    }
    return false;
  }
  function navItems() {
    return Array.prototype.filter.call(
      document.querySelectorAll("[data-nav]"),
      function (el) {
        return !el.hidden && !inClosedDetails(el) && el.getClientRects().length > 0;
      }
    );
  }

  function select(el) {
    document.querySelectorAll("[data-nav].selected").forEach(function (x) {
      x.classList.remove("selected");
    });
    if (!el) return;
    el.classList.add("selected");
    selectedId = el.id;
    el.focus({ preventScroll: true });
    el.scrollIntoView({ block: "nearest", inline: "nearest" });
  }

  function isTyping(t) {
    return t instanceof HTMLElement &&
      (t.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName));
  }

  document.addEventListener("keydown", function (e) {
    if (e.metaKey || e.ctrlKey || e.altKey) return;
    var typing = isTyping(e.target);
    var search = document.getElementById("search");
    if (e.key === "/" && !typing && search) {
      e.preventDefault();
      search.focus();
      search.select();
      return;
    }
    if (e.key === "Escape" && e.target === search) {
      search.blur();
      return;
    }
    if (typing) return;
    if (e.key === "j" || e.key === "k") {
      var items = navItems();
      if (!items.length) return;
      e.preventDefault();
      var i = items.findIndex(function (x) { return x.classList.contains("selected"); });
      if (i < 0) i = 0;
      else i = Math.max(0, Math.min(items.length - 1, i + (e.key === "j" ? 1 : -1)));
      select(items[i]);
    } else if (e.key === "Enter") {
      var current = document.querySelector("[data-nav].selected");
      var expand = current && current.querySelector("[data-expand]");
      if (expand && e.target === current) {
        e.preventDefault();
        expand.click();
      }
    }
  });

  // Cmd+Enter (macOS) or Ctrl+Enter sends the form around a textarea, exactly as clicking its
  // submit button would. requestSubmit keeps htmx hx-post forms and hidden CSRF inputs intact.
  var sending = new WeakSet();
  document.addEventListener("keydown", function (e) {
    if (e.key !== "Enter" || !(e.metaKey || e.ctrlKey) || e.isComposing || e.keyCode === 229) return;
    var t = e.target;
    if (!(t instanceof HTMLTextAreaElement) || !t.form) return;
    var form = t.form;
    e.preventDefault();
    // A button another form owns (`form=`, such as a setting's Approve change) never sends
    // this one.
    var submit = Array.prototype.find.call(
      form.querySelectorAll('button[type="submit"]:not(.quick-reply), input[type="submit"]'),
      function (b) { return b.form === form; }
    );
    // A plan's quick-reply form approves only with a chosen option: the shortcut cannot pick
    // one, so it does nothing there (the server refuses such a submission too).
    if (!submit && form.querySelector('input[name="choose"]')) return;
    if (submit && submit.disabled) return;
    if (sending.has(form) || form.classList.contains("htmx-request")) return;
    sending.add(form);
    setTimeout(function () { sending.delete(form); }, 1000);
    if (form.requestSubmit) form.requestSubmit(submit || undefined);
    else form.submit();
  });

  // Name the shortcut for this platform next to each send button.
  var isMac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent || "");
  function labelSendHints() {
    document.querySelectorAll("[data-send-hint]").forEach(function (el) {
      var text = isMac ? "\u2318\u21b5 Cmd+Enter to send" : "Ctrl+Enter to send";
      if (el.textContent !== text) el.textContent = text;
    });
  }
  labelSendHints();
  document.addEventListener("htmx:load", labelSendHints);

  // Search narrows the selectable items (cards, agents) by their text, tips left out.
  function shownText(el) {
    if (!el.querySelector(".tip")) return el.textContent;
    var copy = el.cloneNode(true);
    copy.querySelectorAll(".tip").forEach(function (t) { t.remove(); });
    return copy.textContent;
  }
  function applySearch() {
    var search = document.getElementById("search");
    var q = search ? search.value.trim().toLowerCase() : "";
    document.querySelectorAll("[data-nav]").forEach(function (el) {
      el.hidden = q !== "" && shownText(el).toLowerCase().indexOf(q) < 0;
    });
    // A group of items (a Backlog project, a Queue priority: data-filter-group) hides when
    // the filter left none of its items, and data-filter-empty="search" says nothing matched.
    // A page's own search box re-decides its own groups in applyListFilters, below.
    // shortcut: only the rows on screen are searched (a capped Backlog project's "N more"
    // are not); fetch them like refetchForSearch does if owners miss them.
    document.querySelectorAll("[data-filter-group]").forEach(function (group) {
      if (!group.querySelector("[data-nav]")) return;
      group.hidden = q !== "" && !group.querySelector("[data-nav]:not([hidden])");
    });
    var empty = document.querySelector('[data-filter-empty="search"]');
    if (empty) {
      empty.hidden = q === "" || document.querySelector("[data-nav]:not([hidden])") !== null;
      var said = empty.querySelector("[data-filter-query]");
      if (said) said.textContent = search.value.trim();
    }
    // Per-card Ack forms sit beside their card (outside the article so live swaps keep their
    // CSRF token); they hide and show together with it.
    document.querySelectorAll("form.ack[data-ack-for]").forEach(function (form) {
      var card = document.getElementById("task-" + form.getAttribute("data-ack-for"));
      form.hidden = !!card && card.hidden;
    });
    updateBulkAck(q !== "");
    applyListFilters();
  }

  // A page's own search box (Projects, Settings: input[data-filter-list="<list id>"])
  // narrows that list as you type, by each row's data-search text. A group in the list
  // (a Settings section, data-filter-group) hides when none of its rows is left, and so does
  // its index link (data-filter-group-link); data-filter-empty says nothing matched. The
  // box's form is the no-script search (?q=), so Enter only filters here.
  function applyListFilters() {
    document.querySelectorAll("input[data-filter-list]").forEach(function (input) {
      var list = document.getElementById(input.getAttribute("data-filter-list"));
      if (!list) return;
      var q = input.value.trim().toLowerCase();
      var shown = 0;
      list.querySelectorAll("[data-search]").forEach(function (row) {
        var match = q === "" || row.getAttribute("data-search").indexOf(q) >= 0;
        if (!match) row.hidden = true;
        else if (!row.hidden) shown += 1;
      });
      list.querySelectorAll("[data-filter-group]").forEach(function (group) {
        var any = group.querySelector("[data-search]:not([hidden])") !== null;
        group.hidden = !any;
        var link = document.querySelector('[data-filter-group-link="' + group.getAttribute("data-filter-group") + '"]');
        if (link) link.hidden = !any;
      });
      var empty = document.querySelector('[data-filter-empty="' + list.id + '"]');
      if (empty) {
        empty.hidden = shown > 0;
        var said = empty.querySelector("[data-filter-query]");
        if (said) said.textContent = input.value.trim();
      }
    });
  }
  // Links that keep a page's search (the Projects filters: nav[data-search-links="<input
  // id>"]) carry the box's live text as their `q`, since typing filters in place and never
  // reloads the page. Without script the server writes the submitted `q` into them.
  function syncSearchLinks() {
    document.querySelectorAll("[data-search-links]").forEach(function (nav) {
      var input = document.getElementById(nav.getAttribute("data-search-links"));
      if (!input) return;
      var q = input.value.trim();
      nav.querySelectorAll("a[href]").forEach(function (a) {
        var url = new URL(a.getAttribute("href"), window.location.href);
        if (q === "") url.searchParams.delete("q");
        else url.searchParams.set("q", q);
        a.setAttribute("href", url.pathname + url.search + url.hash);
      });
    });
  }
  document.addEventListener("input", function (e) {
    if (e.target instanceof Element && e.target.hasAttribute("data-filter-list")) {
      applySearch();
      syncSearchLinks();
    }
  });
  // The filters' counts re-read in place (out of band): their links come back with the
  // page's original `q`.
  document.addEventListener("htmx:afterSettle", syncSearchLinks);
  document.addEventListener("htmx:oobAfterSwap", syncSearchLinks);
  syncSearchLinks();
  document.addEventListener("submit", function (e) {
    var form = e.target;
    if (form instanceof HTMLFormElement && form.querySelector("input[data-filter-list]")) {
      e.preventDefault();
      applySearch();
    }
  }, true);

  // Settings rows save on change (hx-post on the row). Enter in a field of such a form
  // commits that field instead of submitting the whole section (the no-script Save).
  document.addEventListener("keydown", function (e) {
    var t = e.target;
    if (e.key !== "Enter" || !(t instanceof HTMLInputElement) || !t.form) return;
    if (!t.form.hasAttribute("data-save-on-change") || t.type === "checkbox") return;
    e.preventDefault();
    if (t.value !== t.defaultValue) t.dispatchEvent(new Event("change", { bubbles: true }));
  });

  // Review request settings that only apply when Axle posts requests. Keep their values in
  // the DOM and storage while disabling their controls; this also reflects project-level
  // overrides because the selector is the effective value for the selected scope.
  function updateReviewRequestSettings() {
    var requestAs = document.querySelector('[name="review.request_as:value"]');
    if (!requestAs) return;
    var disabled = requestAs.value === "none";
    document.querySelectorAll("[data-review-request-dependent]").forEach(function (row) {
      row.setAttribute("aria-disabled", disabled ? "true" : "false");
      row.querySelectorAll("input, select, textarea, button:not([data-pending-action])").forEach(function (control) {
        control.disabled = disabled;
      });
      var reason = row.querySelector("[data-review-request-disabled]");
      if (reason) reason.hidden = !disabled;
    });
  }
  document.addEventListener("change", function (e) {
    if (e.target instanceof HTMLSelectElement && e.target.name === "review.request_as:value") {
      updateReviewRequestSettings();
    }
  });
  document.addEventListener("htmx:afterSettle", updateReviewRequestSettings);
  updateReviewRequestSettings();

  // Task source fields that only one intake mode uses. Hidden fields still submit; the
  // server ignores the ones its mode does not read, and without script every field shows.
  function updateSourceModeFields() {
    document.querySelectorAll("select[data-source-mode]").forEach(function (select) {
      if (!select.form) return;
      select.form.querySelectorAll("[data-source-for]").forEach(function (field) {
        field.hidden = field.getAttribute("data-source-for") !== select.value;
      });
    });
  }
  document.addEventListener("change", function (e) {
    if (e.target instanceof HTMLSelectElement && e.target.hasAttribute("data-source-mode")) {
      updateSourceModeFields();
    }
  });
  document.addEventListener("htmx:afterSettle", updateSourceModeFields);
  updateSourceModeFields();

  // A saved setting's toast (with Undo) stays 10 seconds; only the last 3 are kept.
  (function () {
    var region = document.getElementById("toasts");
    if (!region || typeof MutationObserver !== "function") return;
    new MutationObserver(function () {
      var toasts = region.querySelectorAll("[data-setting-toast]:not([data-timed])");
      toasts.forEach(function (t) {
        t.setAttribute("data-timed", "");
        setTimeout(function () { t.remove(); }, 10000);
      });
      var all = region.querySelectorAll("[data-setting-toast]");
      for (var i = 0; i < all.length - 3; i++) all[i].remove();
    }).observe(region, { childList: true });
  })();

  // An old link to a project's row on the list (/ui/projects#project-<id>) opens its page.
  function followProjectAnchor() {
    var m = /^#project-([0-9a-f-]{36})$/.exec(window.location.hash);
    if (m && window.location.pathname === "/ui/projects") {
      window.location.replace("/ui/projects/" + m[1]);
    }
  }
  followProjectAnchor();
  window.addEventListener("hashchange", followProjectAnchor);

  // After a boosted link with a fragment, htmx looks the target up with querySelector("#" + id),
  // so an id with a dot (setting-work.max_parallel_builds) never matches: find it by id here.
  function scrollToBoostedAnchor(e) {
    var info = e.detail && e.detail.boosted && e.detail.pathInfo;
    if (!info || !info.anchor) return;
    var id;
    try { id = decodeURIComponent(info.anchor); } catch (err) { id = info.anchor; }
    var target = document.getElementById(id);
    if (!target) return;
    target.scrollIntoView({ block: "start" });
    if (target.getAttribute("tabindex") !== null) target.focus({ preventScroll: true });
  }
  document.addEventListener("htmx:afterSettle", scrollToBoostedAnchor);

  // Bulk-ack forms (Ack all, Ack these) post every rendered id; while the filter hides cards
  // they must only post the visible ones, and the button says how many that is.
  function visibleAckInputs(form) {
    return Array.prototype.filter.call(
      form.querySelectorAll("input[data-ack-for]"),
      function (i) {
        var card = document.getElementById("task-" + i.getAttribute("data-ack-for"));
        return !card || !card.hidden;
      }
    );
  }
  function updateBulkAck(filtering) {
    document.querySelectorAll("form[data-bulk-ack]").forEach(function (form) {
      var btn = form.querySelector("button[type=submit]");
      if (!btn) return;
      if (btn.getAttribute("data-label") === null) {
        btn.setAttribute("data-label", btn.textContent);
      }
      btn.textContent = filtering
        ? "Ack " + visibleAckInputs(form).length + " shown"
        : btn.getAttribute("data-label");
    });
  }
  // Capture phase: this runs before htmx reads the form (boosted forms post through htmx).
  document.addEventListener("submit", function (e) {
    var form = e.target;
    if (!(form instanceof HTMLFormElement) || !form.hasAttribute("data-bulk-ack")) return;
    var shown = visibleAckInputs(form);
    if (shown.length === 0) {
      e.preventDefault();
      e.stopPropagation();
      return;
    }
    form.querySelectorAll("input[data-ack-for]").forEach(function (i) {
      i.disabled = shown.indexOf(i) < 0;
    });
  }, true);
  document.addEventListener("input", function (e) {
    if (e.target && e.target.id === "search") {
      applySearch();
      refetchForSearch();
    }
  });

  // Cards whose subtask list is open; a live swap re-renders a card closed, so reopen it
  // (which also reloads the children).
  var openCards = new Set();
  document.addEventListener("toggle", function (e) {
    var d = e.target;
    if (!(d instanceof HTMLDetailsElement) || !d.classList.contains("children")) return;
    var card = d.closest(".card");
    if (!card || !card.id) return;
    if (d.open) openCards.add(card.id);
    else openCards.delete(card.id);
  }, true);

  function restoreOpen() {
    openCards.forEach(function (id) {
      var d = document.querySelector("#" + CSS.escape(id) + " > details.children");
      if (d && !d.open) d.open = true;
    });
  }

  // A lease element carries the seconds left when it was rendered (`data-lease-left`) out of
  // the lease's length (`data-lease-ttl`). Counting from when this page first saw the element
  // keeps it independent of the browser's clock. `--lease` (0..1) sizes the occupancy bar.
  var seenAt = new WeakMap();

  function leaseText(left) {
    var s = Math.ceil(left);
    if (s <= 0) return "expired";
    if (s < 60) return s + "s left";
    if (s < 3600) return Math.floor(s / 60) + "m left";
    return Math.floor(s / 3600) + "h " + Math.floor((s % 3600) / 60) + "m left";
  }

  function tickLeases() {
    var now = performance.now();
    document.querySelectorAll("[data-lease-left]").forEach(function (el) {
      if (!seenAt.has(el)) seenAt.set(el, now);
      var ttl = Number(el.getAttribute("data-lease-ttl")) || 1;
      var left = Number(el.getAttribute("data-lease-left")) - (now - seenAt.get(el)) / 1000;
      left = Math.max(0, Math.min(ttl, left));
      el.style.setProperty("--lease", (left / ttl).toFixed(4));
      var state = left <= 0 ? "expired" : left * 5 < ttl ? "low" : "ok";
      if (el.getAttribute("data-lease-state") !== state) el.setAttribute("data-lease-state", state);
      var label = el.querySelector(".lease-left");
      var text = leaseText(left);
      if (label && label.textContent !== text) label.textContent = text;
    });
  }
  tickLeases();
  setInterval(tickLeases, 1000);
  document.addEventListener("htmx:load", tickLeases);

  // A share bar carries its fraction (0..1) in `data-share`; `--share` sizes its ink fill.
  function sizeShares() {
    document.querySelectorAll(".share-bar[data-share]").forEach(function (el) {
      var f = Math.max(0, Math.min(1, Number(el.getAttribute("data-share")) || 0));
      el.style.setProperty("--share", f.toFixed(4));
    });
  }
  sizeShares();
  document.addEventListener("htmx:load", sizeShares);

  // A timeline bar carries its start and length in the shown range (0..1) in `data-from` and
  // `data-len`; `--from`/`--len` place its ink.
  function sizeSpans() {
    document.querySelectorAll(".span-bar[data-from]").forEach(function (el) {
      ["from", "len"].forEach(function (k) {
        var f = Math.max(0, Math.min(1, Number(el.getAttribute("data-" + k)) || 0));
        el.style.setProperty("--" + k, f.toFixed(4));
      });
    });
  }
  sizeSpans();
  document.addEventListener("htmx:load", sizeSpans);

  // `data-countdown` holds the seconds left when rendered (a pending code or login); the text
  // counts down from when this page first saw the element, like the lease bars.
  var countdownSeen = new WeakMap();

  function tickCountdowns() {
    var now = performance.now();
    document.querySelectorAll("[data-countdown]").forEach(function (el) {
      if (!countdownSeen.has(el)) countdownSeen.set(el, now);
      var left = Number(el.getAttribute("data-countdown")) - (now - countdownSeen.get(el)) / 1000;
      var s = Math.max(0, Math.ceil(left));
      var text = s === 0
        ? "expired"
        : "expires in " + Math.floor(s / 60) + ":" + ("0" + (s % 60)).slice(-2);
      if (el.textContent !== text) el.textContent = text;
      // A code that has expired can no longer be used: stop offering to copy it.
      var scope = el.getAttribute("data-expire-scope");
      var box = scope && document.getElementById(scope);
      if (box && s === 0 && !box.hasAttribute("data-expired")) {
        box.setAttribute("data-expired", "");
        box.querySelectorAll("[data-copy]").forEach(function (b) {
          b.disabled = true;
          b.hidden = true;
        });
      }
    });
  }
  tickCountdowns();
  setInterval(tickCountdowns, 1000);
  document.addEventListener("htmx:load", tickCountdowns);

  // A `<time datetime>` the server rendered as a relative time ("5m ago", `views::ago`) keeps
  // counting in the viewer's locale, and its title shows the viewer's local date and time.
  // Other `<time>`s (dates, durations) keep their text; without JS the server's text stays.
  var agoSeen = new WeakMap();
  var agoUnits = [["day", 86400], ["hour", 3600], ["minute", 60], ["second", 1]];
  var relTime = window.Intl && Intl.RelativeTimeFormat
    ? new Intl.RelativeTimeFormat() // numeric: an elapsed day is "1 day ago", not "yesterday"
    : null;
  var localTime = relTime && new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });

  function tickAgo() {
    if (!relTime) return;
    var now = Date.now();
    document.querySelectorAll("time[datetime]").forEach(function (el) {
      if (!agoSeen.has(el)) agoSeen.set(el, /^\d+[smhd] ago$/.test(el.textContent.trim()));
      var t = new Date(el.getAttribute("datetime"));
      if (!agoSeen.get(el) || isNaN(t)) return;
      // Like the server: a time slightly ahead of this clock reads as now, units round down.
      var secs = Math.max(0, Math.floor((now - t) / 1000));
      var u = agoUnits.filter(function (u) { return secs >= u[1]; })[0] || agoUnits[3];
      var text = relTime.format(-Math.floor(secs / u[1]), u[0]);
      var title = localTime.format(t);
      if (el.textContent !== text) el.textContent = text;
      if (el.title !== title) el.title = title;
    });
  }
  tickAgo();
  setInterval(tickAgo, 30000);
  document.addEventListener("htmx:load", tickAgo);

  // Copy buttons (`data-copy` names the element whose text to copy). The button says what
  // happened: "Copied", or "Press Ctrl+C" when the browser blocks clipboard access and the
  // text is selected instead.
  document.addEventListener("click", function (e) {
    var btn = e.target instanceof Element ? e.target.closest("[data-copy]") : null;
    if (!btn) return;
    var target = document.getElementById(btn.getAttribute("data-copy"));
    if (!target) return;
    var text = target.textContent.trim();
    var original = btn.getAttribute("data-label") || btn.textContent;
    btn.setAttribute("data-label", original);
    function say(message) {
      btn.textContent = message;
      setTimeout(function () { btn.textContent = original; }, 2000);
    }
    function selectText() {
      var range = document.createRange();
      range.selectNodeContents(target);
      var sel = window.getSelection();
      sel.removeAllRanges();
      sel.addRange(range);
      say("Press Ctrl+C");
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(function () { say("Copied"); }, selectText);
    } else {
      selectText();
    }
  });

  // The Needs you strip (`details[data-needs-strip]`) stays open or closed per browser. A live
  // refresh renders it closed, so the saved state is put back on every new strip. Storage may
  // be unavailable (private windows, blocked site data): this page's own memory still holds.
  var STRIP_KEY = "axl.needs-strip";
  var stripOpen = null;
  function savedStripOpen() {
    if (stripOpen !== null) return stripOpen;
    try {
      return window.localStorage.getItem(STRIP_KEY) === "open";
    } catch (err) {
      return false;
    }
  }
  function restoreStrip() {
    var strip = document.querySelector("details[data-needs-strip]");
    if (strip && savedStripOpen() && !strip.open) strip.open = true;
  }
  document.addEventListener("toggle", function (e) {
    var d = e.target;
    if (!(d instanceof HTMLDetailsElement) || !d.hasAttribute("data-needs-strip")) return;
    stripOpen = d.open;
    try {
      window.localStorage.setItem(STRIP_KEY, d.open ? "open" : "closed");
    } catch (err) {
      // Not stored: it stays as it is on this page until it reloads.
    }
  }, true);
  // Only once htmx has processed the new strip (htmx:load: the page at start, a pushed or
  // re-fetched region after its swap): its rows load on its `toggle once` trigger, which htmx
  // attaches while processing. Opening it earlier (on htmx:afterSwap) queues the toggle
  // event before that listener exists, so the strip stayed open with no rows, only the
  // fallback link, after every push.
  function holdsStrip(el) {
    return el === document.body || (el instanceof Element &&
      (el.matches("details[data-needs-strip]") || !!el.querySelector("details[data-needs-strip]")));
  }
  document.addEventListener("htmx:load", function (e) {
    if (holdsStrip(e.target)) restoreStrip();
  });

  // The strip's "(N snoozed)" links to /ui/needs#snoozed: open its collapsed lists there.
  function openSnoozed() {
    if (window.location.hash !== "#snoozed") return;
    document.querySelectorAll("#snoozed > details").forEach(function (d) {
      // An empty list is hidden (its count is 0): leave it closed.
      if (!d.querySelector(".count[data-empty]")) d.open = true;
    });
  }
  openSnoozed();
  window.addEventListener("hashchange", openSnoozed);

  // Live swaps replace elements: keep the filter, the selection and open subtask lists. The
  // Needs you strip's open state is put back on htmx:load (above), not here.
  function afterSwap() {
    applySearch();
    restoreOpen();
    tickLeases();
    if (selectedId) {
      var el = document.getElementById(selectedId);
      if (el) el.classList.add("selected");
    }
  }
  // A live refresh of a region marked data-keep-drafts (Needs you, the task page's live
  // section with its plan form, Home's panel) must not wipe something being written or
  // confirmed: while it has focus, an open disclosure or confirm dialog, or a typed but
  // unsent field, the refresh waits, and runs once the draft is gone (sent, cleared, closed
  // or abandoned with focus elsewhere).
  function hasDraft(region) {
    return regionHasDraft(region) || alsoRegions(region).some(regionHasDraft);
  }
  // A region may name sibling regions refreshed together with it (data-drafts-also), such as
  // the task page's actions sidebar; a draft or focus there defers the refresh too.
  function alsoRegions(region) {
    var sel = region.getAttribute("data-drafts-also");
    return sel ? Array.prototype.slice.call(document.querySelectorAll(sel)) : [];
  }
  // A control whose own action asks its region to refresh (data-refocus="<key>", e.g. Check
  // again) stays focused after a click or key press. Once its form is sent, that focus no
  // longer holds the refresh, and after the swap focus returns to its replacement.
  var refocus = null;
  document.addEventListener("submit", function (e) {
    var b = e.target.querySelector && e.target.querySelector("[data-refocus]");
    if (b) refocus = b.getAttribute("data-refocus");
  }, true);
  // Focus moved to another control: the exemption ends there.
  document.addEventListener("focusin", function (e) {
    if (refocus !== null && e.target.getAttribute("data-refocus") !== refocus) refocus = null;
  });
  function refocusAfterSwap() {
    if (refocus === null) return;
    var active = document.activeElement;
    if (active && active !== document.body && document.contains(active)) return;
    var b = document.querySelector('[data-refocus="' + CSS.escape(refocus) + '"]');
    refocus = null;
    if (b) b.focus();
  }
  document.addEventListener("htmx:afterSettle", refocusAfterSwap);
  // The Needs you strip's own open state and its summary's focus are not drafts: the strip
  // keeps refreshing while it is open. An open row's Reply is one.
  function regionHasDraft(region) {
    var active = document.activeElement;
    if (region.contains(active) && active !== region &&
        !active.matches("details[data-needs-strip] > summary") &&
        !(refocus !== null && active.getAttribute("data-refocus") === refocus)) {
      return true;
    }
    // A list hidden because its live count reached 0 is not a disclosure being read.
    if (region.querySelector("details[open]:not([data-needs-strip]):not(:has(> summary .count[data-empty])), dialog[open]")) return true;
    return Array.prototype.some.call(
      region.querySelectorAll("textarea, input[type=text], input:not([type])"),
      function (f) { return f.value.trim() !== ""; }
    );
  }
  document.addEventListener("htmx:beforeRequest", function (e) {
    var region = e.detail.elt;
    if (!region || !region.matches || !region.matches("[data-keep-drafts]")) return;
    if (hasDraft(region)) {
      region.dataset.stale = "1";
      e.preventDefault();
    }
  });
  function catchUp() {
    document.querySelectorAll("[data-keep-drafts][data-stale]").forEach(function (region) {
      if (hasDraft(region)) return;
      delete region.dataset.stale;
      htmx.trigger(region, "axl:refresh");
    });
  }
  // `close` (a dialog closing) does not bubble; the capture listener still sees it.
  ["focusout", "input", "toggle", "close"].forEach(function (name) {
    document.addEventListener(name, function () { setTimeout(catchUp, 0); }, true);
  });

  // New task: the lead project cannot also be an extra project.
  function syncLead(form) {
    if (!form) return;
    var lead = form.querySelector('select[name="project"]');
    if (!lead) return;
    form.querySelectorAll('input[name="also"]').forEach(function (box) {
      var isLead = box.value === lead.value;
      box.disabled = isLead;
      if (isLead) box.checked = false;
    });
  }
  document.addEventListener("change", function (e) {
    if (
      e.target &&
      (e.target.id === "new-project" || e.target.id === "new-project-dialog")
    ) {
      syncLead(e.target.closest("form"));
    }
  });
  document.querySelectorAll(".new-task form").forEach(syncLead);

  document.addEventListener("htmx:afterSettle", afterSwap);
  document.addEventListener("htmx:sseMessage", afterSwap);
  document.addEventListener("htmx:afterSwap", afterSwap);
  document.addEventListener("htmx:oobAfterSwap", afterSwap);


  // Boosted navigation swaps only <main>; the kept top bar marks the new page's item, and
  // More names the current page when it sits in its menu ("More: Settings").
  function markCurrentTab() {
    var main = document.getElementById("main");
    if (!main) return;
    var href = main.getAttribute("data-nav-current") || "";
    var underMore = "";
    document.querySelectorAll("nav.tabs a[data-nav-item]").forEach(function (a) {
      if (href && a.getAttribute("href") === href) {
        a.setAttribute("aria-current", "page");
        if (a.closest("details.more")) underMore = a.textContent.trim();
      } else a.removeAttribute("aria-current");
    });
    var more = document.querySelector("details.more");
    if (more) {
      more.open = false;
      var label = more.querySelector("[data-more-current]");
      if (label) label.textContent = underMore ? ": " + underMore : "";
      var summary = more.querySelector("summary");
      if (summary) summary.toggleAttribute("data-current", !!underMore);
    }
  }
  document.addEventListener("htmx:afterSettle", function (e) {
    if (e.target && e.target.id === "main") {
      markCurrentTab();
      // A new page's columns arrive capped: a filter kept in the bar asks for every card.
      fetchedAll = false;
      if (searchQuery() !== "") refetchForSearch();
      // A boosted link to /ui/needs#snoozed pushes the URL without a hashchange.
      if (window.location.hash === "#snoozed") openSnoozed();
    }
    if (e.target === document.body) markCurrentTab();
  });

  // The live stream's first event carries the session's CSRF token: `reload` when the stream
  // had to start a fresh session (the server restarted, or the session expired), `session`
  // otherwise (another tab may have renewed the shared cookie already). When it is not this
  // page's token, the page catches up. With something typed on the page (a reply, a plan
  // note, a token being pasted), the page keeps it: the new token replaces the old one in the
  // meta tag and in every form, and a toast says so. Otherwise the page reloads, once per 30
  // seconds at most, so a browser that drops the cookie cannot loop.
  var DRAFT_FIELDS = "textarea, input:not([type]), input[type=text], input[type=password], " +
    "input[type=url], input[type=email], input[type=number], input[type=tel], " +
    "input[type=date], input[type=time], input[type=datetime-local]";
  // Any control changed from what the page was served with: typed or cleared text, a ticked
  // or unticked box, another option picked.
  function pageHasDraft() {
    var changed = function (f) { return !f.disabled && f.value !== f.defaultValue; };
    var toggled = function (f) { return !f.disabled && f.checked !== f.defaultChecked; };
    var picked = function (s) {
      return !s.disabled && Array.prototype.some.call(s.options, function (o) {
        return o.selected !== o.defaultSelected;
      });
    };
    var all = function (sel, test) {
      return Array.prototype.some.call(document.querySelectorAll(sel), test);
    };
    return all(DRAFT_FIELDS, changed) ||
      all("input[type=checkbox], input[type=radio]", toggled) ||
      all("select", picked);
  }
  function adoptToken(token) {
    var meta = document.querySelector('meta[name="csrf-token"]');
    if (meta) meta.setAttribute("content", token);
    document.querySelectorAll('input[name="csrf"]').forEach(function (input) {
      input.value = token;
    });
  }
  function reloadOnRenewedSession(e) {
    var token = e && typeof e.data === "string" ? e.data.trim() : "";
    if (!token || token === csrfToken()) return;
    if (pageHasDraft()) {
      adoptToken(token);
      document.body.dispatchEvent(new CustomEvent("toast", {
        detail: { text: "Session refreshed; your draft is kept.", tone: "warn" }
      }));
      return;
    }
    var now = Date.now();
    var last = 0;
    try {
      last = Number(sessionStorage.getItem("axl-session-reload") || 0);
      sessionStorage.setItem("axl-session-reload", String(now));
    } catch (_) {}
    if (now - last > 30000) location.reload();
    else adoptToken(token);
  }
  document.addEventListener("htmx:sseOpen", function (e) {
    var source = e.detail && e.detail.source;
    if (!source) return;
    source.addEventListener("reload", reloadOnRenewedSession);
    source.addEventListener("session", reloadOnRenewedSession);
  });

  // A pushed region (the Needs you strip) waits while something is being written in it,
  // like a re-fetch does; it catches up once the draft is gone.
  document.addEventListener("htmx:sseBeforeMessage", function (e) {
    var region = e.target;
    if (!region || !region.matches || !region.matches("[data-keep-drafts]")) return;
    if (hasDraft(region)) {
      region.dataset.stale = "1";
      e.preventDefault();
    }
  });

  // Tips (ui::tipped) show on hover and focus in CSS; Esc hides the open one until the
  // pointer and focus have left it (WCAG 1.4.13, dismissible).
  document.addEventListener("keydown", function (e) {
    if (e.key !== "Escape") return;
    document.querySelectorAll(".has-tip:hover, .has-tip:focus-within").forEach(function (t) {
      t.setAttribute("data-tip-off", "");
    });
  });
  ["mouseout", "focusout"].forEach(function (name) {
    document.addEventListener(name, function (e) {
      var t = e.target instanceof Element ? e.target.closest(".has-tip[data-tip-off]") : null;
      if (!t) return;
      setTimeout(function () {
        if (!t.matches(":hover, :focus-within")) t.removeAttribute("data-tip-off");
      }, 0);
    });
  });

  // Without CSS anchor positioning a tip is placed from here, fixed to the viewport under
  // its element (above it near the bottom), so a scrolling board column never clips it. An
  // open tip follows its element when the page or a column scrolls, or the window resizes.
  if (!(window.CSS && CSS.supports("position-anchor: --tip") && CSS.supports("anchor-scope: --tip"))) {
    var placeTip = function (t) {
      var tip = t.querySelector(":scope > .tip");
      if (!tip) return;
      var r = t.getBoundingClientRect();
      tip.style.position = "fixed";
      tip.style.left = Math.max(8, Math.min(r.left, window.innerWidth - 328)) + "px";
      tip.style.top = (r.bottom + 4) + "px";
      requestAnimationFrame(function () {
        var h = tip.getBoundingClientRect().height;
        if (r.bottom + 4 + h > window.innerHeight && r.top - 4 - h >= 0) {
          tip.style.top = (r.top - 4 - h) + "px";
        }
      });
    };
    ["mouseover", "focusin"].forEach(function (name) {
      document.addEventListener(name, function (e) {
        var t = e.target instanceof Element ? e.target.closest(".has-tip") : null;
        if (t) placeTip(t);
      });
    });
    var tipFrame = 0;
    var followTips = function () {
      if (tipFrame) return;
      tipFrame = requestAnimationFrame(function () {
        tipFrame = 0;
        document.querySelectorAll(".has-tip:hover, .has-tip:focus-within").forEach(placeTip);
      });
    };
    document.addEventListener("scroll", followTips, { capture: true, passive: true });
    window.addEventListener("resize", followTips, { passive: true });
  }

  // The board's Key closes on a click outside it or on Escape.
  function closeKeys(except) {
    document.querySelectorAll("details.key[open]").forEach(function (d) {
      if (d !== except) d.open = false;
    });
  }
  document.addEventListener("click", function (e) {
    closeKeys(e.target instanceof Element ? e.target.closest("details.key") : null);
  });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape") closeKeys(null);
  });

  // A control marked data-autosubmit (the project picker on the board and Settings)
  // submits its form on change; the form's button remains the no-script fallback and the GET
  // form keeps the choice in the address bar.
  document.addEventListener("change", function (e) {
    var t = e.target;
    if (t && t.hasAttribute && t.hasAttribute("data-autosubmit") && t.form) t.form.requestSubmit();
  });

  // Confirm dialogs (ConfirmDialog): a labelled button opens its native <dialog>; Cancel or
  // Esc closes it, and the browser returns focus to the opener.
  document.addEventListener("click", function (e) {
    var t = e.target instanceof Element ? e.target : null;
    if (!t) return;
    var opener = t.closest("[data-dialog-open]");
    if (opener) {
      var dialog = document.getElementById(opener.getAttribute("data-dialog-open"));
      if (dialog && typeof dialog.showModal === "function") dialog.showModal();
      return;
    }
    var closer = t.closest("[data-dialog-close]");
    if (closer) {
      var d = closer.closest("dialog");
      if (d) d.close();
    }
  });

  // More: closes on a click outside it or on Escape (focus returns to its summary).
  document.addEventListener("click", function (e) {
    var t = e.target instanceof Element ? e.target : null;
    document.querySelectorAll("details.more[open]").forEach(function (d) {
      if (!t || !d.contains(t) || (t.closest("a") && d.contains(t.closest("a")))) d.open = false;
    });
  });
  document.addEventListener("keydown", function (e) {
    if (e.key !== "Escape") return;
    document.querySelectorAll("details.more[open]").forEach(function (d) {
      d.open = false;
      var s = d.querySelector("summary");
      if (s) s.focus();
    });
  });

  // The ⌘K / Ctrl+K palette (spec C.5): a native modal <dialog>, so focus stays inside it
  // and Esc closes it; on close, focus returns to where it was. Results come from
  // /ui/search/results as server-rendered (escaped) HTML; arrows move between them and
  // Enter follows the focused link or button. Without script, the bar's link opens the
  // /ui/search page instead.
  var paletteReturn = null;
  var isMac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent || "");
  document.querySelectorAll("[data-palette-key]").forEach(function (k) {
    k.textContent = isMac ? "\u2318K" : "Ctrl K";
  });
  document.documentElement.classList.add("js");
  function palette() { return document.getElementById("palette"); }
  function openPalette() {
    var d = palette();
    if (!d || typeof d.showModal !== "function") return false;
    if (d.open) return true;
    paletteReturn = document.activeElement;
    d.showModal();
    var input = document.getElementById("palette-q");
    if (input) {
      input.value = "";
      input.focus();
      if (window.htmx) window.htmx.trigger(input, "palette-open");
    }
    return true;
  }
  function paletteItems() {
    var d = palette();
    return d ? Array.prototype.slice.call(d.querySelectorAll("[data-palette-item]")) : [];
  }
  document.addEventListener("click", function (e) {
    var t = e.target instanceof Element ? e.target.closest("[data-palette-open]") : null;
    if (t && openPalette()) {
      e.preventDefault();
      e.stopPropagation();
    }
  }, true);
  document.addEventListener("keydown", function (e) {
    if ((e.metaKey || e.ctrlKey) && !e.altKey && !e.shiftKey && (e.key === "k" || e.key === "K")) {
      var d = palette();
      if (d && d.open) { e.preventDefault(); d.close(); return; }
      if (openPalette()) e.preventDefault();
      return;
    }
    var dlg = palette();
    if (!dlg || !dlg.open || !dlg.contains(e.target)) return;
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    var items = paletteItems();
    if (!items.length) return;
    e.preventDefault();
    var i = items.indexOf(document.activeElement);
    if (e.key === "ArrowDown") i = i < 0 ? 0 : Math.min(items.length - 1, i + 1);
    else if (i <= 0) { document.getElementById("palette-q").focus(); return; }
    else i -= 1;
    items[i].focus();
  });
  // Enter in the field opens the first result, as a jump, but only from results for what is
  // typed now: the fragment's data-query names the query it answers. While those results
  // are on their way (the 120 ms debounce, then the request), Enter is held and acted on
  // when they land; if the request fails, the form opens the search page for the query.
  var paletteEnterPending = false;
  function paletteResultsCurrent(input) {
    var r = document.querySelector("#palette-results [data-component='palette-results']");
    return !!r && r.getAttribute("data-query") === input.value.trim();
  }
  function paletteJump(input) {
    var first = paletteItems()[0];
    if (first) first.click();
    else if (input.form) input.form.submit();
  }
  document.addEventListener("keydown", function (e) {
    if (e.key !== "Enter" || !(e.target instanceof Element) || e.target.id !== "palette-q") return;
    var input = e.target;
    if (paletteResultsCurrent(input)) {
      paletteEnterPending = false;
      if (paletteItems()[0]) { e.preventDefault(); paletteItems()[0].click(); }
      return;
    }
    // No script runtime to fetch with: let the form open the search page.
    if (!window.htmx) return;
    e.preventDefault();
    paletteEnterPending = true;
    // Ask now instead of waiting out the debounce; a request already in flight for an
    // older value is followed by this one.
    window.htmx.trigger(input, "search");
  });
  document.addEventListener("input", function (e) {
    if (e.target instanceof Element && e.target.id === "palette-q") paletteEnterPending = false;
  });
  document.addEventListener("htmx:afterSettle", function (e) {
    if (!paletteEnterPending || !(e.target instanceof Element) || e.target.id !== "palette-results") return;
    var input = document.getElementById("palette-q");
    var d = palette();
    if (!input || !d || !d.open || !paletteResultsCurrent(input)) return;
    paletteEnterPending = false;
    paletteJump(input);
  });
  ["htmx:responseError", "htmx:sendError", "htmx:timeout"].forEach(function (name) {
    document.addEventListener(name, function (e) {
      var input = document.getElementById("palette-q");
      if (!paletteEnterPending || e.target !== input) return;
      paletteEnterPending = false;
      if (input.form) input.form.submit();
    });
  });
  document.addEventListener("close", function (e) {
    if (e.target !== palette()) return;
    paletteEnterPending = false;
    var back = paletteReturn;
    paletteReturn = null;
    if (back && typeof back.focus === "function" && document.contains(back)) back.focus();
  }, true);
  // A palette link navigates (boosted); close the dialog so the new page is not covered.
  document.addEventListener("click", function (e) {
    var a = e.target instanceof Element ? e.target.closest("#palette a[data-palette-item]") : null;
    var d = palette();
    if (a && d && d.open) d.close();
  });

  // Go-to shortcuts and the keyboard help (spec C.5): `g` then a key opens a page; `?`
  // opens the help dialog. The help dialog's links (data-go-key, from GO_KEYS in
  // src/ui/components/shell.rs) are the one list of them. Nothing fires while you type in
  // a field, hold a modifier, or have another dialog open.
  var goPending = 0;
  function anyDialogOpen() {
    return !!document.querySelector("dialog[open]");
  }
  function goTo(key) {
    var link = document.querySelector('#keys-help a[data-go-key="' + key + '"]');
    if (!link) return false;
    var href = link.getAttribute("href");
    // The kept top bar's link navigates boosted (content-only), like a click on it.
    var nav = document.querySelector('nav.tabs a[data-nav-item][href="' + href + '"]');
    (nav || link).click();
    return true;
  }
  document.addEventListener("keydown", function (e) {
    if (e.metaKey || e.ctrlKey || e.altKey || e.isComposing) return;
    var t = e.target;
    if (t instanceof HTMLElement &&
        (t.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName))) {
      goPending = 0;
      return;
    }
    var help = document.getElementById("keys-help");
    if (e.key === "?") {
      if (!help || typeof help.showModal !== "function") return;
      e.preventDefault();
      goPending = 0;
      if (help.open) help.close();
      else if (!anyDialogOpen()) help.showModal();
      return;
    }
    if (goPending && Date.now() - goPending < 1500) {
      goPending = 0;
      if (e.key.length === 1 && goTo(e.key.toLowerCase())) {
        e.preventDefault();
        if (help && help.open) help.close();
      }
      return;
    }
    goPending = 0;
    if (e.key === "g" && !e.shiftKey && (!anyDialogOpen() || (help && help.open))) goPending = Date.now();
  });
  // A go-to link in the help dialog closes it as it navigates.
  document.addEventListener("click", function (e) {
    var a = e.target instanceof Element ? e.target.closest("#keys-help a[data-go-key]") : null;
    var help = document.getElementById("keys-help");
    if (a && help && help.open) help.close();
  });

  // Toasts: a response's HX-Trigger {"toast": {"text": "...", "tone": "ok"}} adds one to the
  // shell's #toasts region (aria-live), which clears it after a few seconds.
  document.body.addEventListener("toast", function (e) {
    var region = document.getElementById("toasts");
    var d = e.detail || {};
    var text = typeof d === "string" ? d : (d.text || d.value || "");
    if (!region || !text) return;
    var toast = document.createElement("p");
    toast.className = "toast";
    toast.setAttribute("role", "status");
    toast.setAttribute("data-tone", d.tone === "ok" ? "ok" : "warn");
    toast.textContent = text;
    region.appendChild(toast);
    setTimeout(function () { toast.remove(); }, 6000);
  });
})();
