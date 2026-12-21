// axle searchable picker (templates/components/picker.html, DESIGN.md "Picker").
//
// Turns each `select[data-picker]` into the WAI-ARIA 1.2 combobox pattern: a text field
// (role=combobox) that filters a listbox popup, with chips for a `multiple` select. The
// native select stays in the form, visually hidden, and is the source of truth: every choice
// is written back to its options and announced with a bubbling `input` and `change`, so
// form submits and `hx-trigger="change"` keep working. Without this script the select is a
// plain, working select.
//
// `data-initial` on options: what an empty query shows (a project picker's Recent group);
// typing matches every option, and the server's results join them. Without any such option
// an empty query shows them all.
//
// A label `org › name` shows its org in a dimmer `pick-org` span; the text is unchanged.
// Typed text matches word by word (split on spaces, `›` and `/`), each word anywhere in the
// label or its group, so `acme axle` finds `acme › axle`.
//
// `data-picker-src`: a same-origin URL; the typed text is appended (URI-encoded) and the
// answer is a fragment of `<option>` elements (optionally in `<optgroup>`s, kept), merged
// with the selected options so a selection is never lost.
//
// Self-contained (no app.js hooks): enhances on load and on every htmx:load/afterSettle,
// once per select (`data-picker-ready`). Styles are classes and attributes, never inline.
(function () {
  "use strict";

  var READY = "data-picker-ready";
  var ORG_SEP = " › ";
  var PAGE = 10;
  var DEBOUNCE_MS = 200;
  var uid = 0;
  var open = [];

  function fold(s) {
    s = String(s || "");
    if (s.normalize) s = s.normalize("NFD").replace(/[̀-ͯ]/g, "");
    return s.toLowerCase();
  }

  function el(tag, cls, attrs) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (attrs) for (var k in attrs) e.setAttribute(k, attrs[k]);
    return e;
  }

  function sameOrigin(url) {
    try {
      return new URL(url, window.location.href).origin === window.location.origin;
    } catch (_) {
      return false;
    }
  }

  function enhance(select) {
    if (select.hasAttribute(READY)) return;
    select.setAttribute(READY, "");
    var multi = select.multiple;
    var base = select.id || "picker-" + ++uid;
    if (!select.id) select.id = base;
    var label = select.labels && select.labels.length ? select.labels[0] : null;
    if (label && !label.id) label.id = base + "-label";
    var labelText = label ? label.textContent.trim() : select.getAttribute("aria-label") || "";
    var src = select.getAttribute("data-picker-src") || "";
    if (src && !sameOrigin(src)) src = "";

    var wrap = el("div", "pick");
    if (multi) wrap.setAttribute("data-multiple", "");
    var field = el("div", "pick-field");
    var chips = null;
    var count = null;
    if (multi) {
      chips = el("ul", "pick-chips", { "aria-label": "Selected " + labelText });
      count = el("span", "pick-count visually-hidden", { id: base + "-count" });
    }
    var listId = base + "-listbox";
    var input = el("input", "pick-input", {
      type: "text",
      id: base + "-combo",
      role: "combobox",
      "aria-autocomplete": "list",
      "aria-expanded": "false",
      "aria-controls": listId,
      autocomplete: "off",
      autocapitalize: "off",
      spellcheck: "false"
    });
    if (label) input.setAttribute("aria-labelledby", label.id);
    else if (labelText) input.setAttribute("aria-label", labelText);
    if (count) input.setAttribute("aria-describedby", count.id);
    var placeholder = select.getAttribute("data-picker-placeholder");
    if (placeholder) input.placeholder = placeholder;
    if (select.disabled) input.disabled = true;
    var list = el("div", "pick-list", { id: listId, role: "listbox" });
    if (label) list.setAttribute("aria-labelledby", label.id);
    else if (labelText) list.setAttribute("aria-label", labelText);
    if (multi) list.setAttribute("aria-multiselectable", "true");
    list.hidden = true;
    var status = el("div", "pick-status", { role: "status", "aria-live": "polite" });

    if (chips) field.appendChild(chips);
    field.appendChild(input);
    if (count) field.appendChild(count);
    wrap.appendChild(field);
    var pop = el("div", "pick-pop");
    pop.appendChild(list);
    pop.appendChild(status);
    wrap.appendChild(pop);
    select.parentNode.insertBefore(wrap, select.nextSibling);

    // The native select keeps its place in the form but leaves the tab order and the
    // accessibility tree; its label now names (and focuses) the text field.
    select.setAttribute("tabindex", "-1");
    select.setAttribute("aria-hidden", "true");
    if (label) label.htmlFor = input.id;

    var rows = []; // { row, opt, text } in native order
    var visible = [];
    var active = -1;
    var query = "";
    var typed = false;
    var hits = null; // values the server matched for the current query
    var searching = false;
    var failed = false;
    var timer = null;
    var seq = 0;
    var abort = null;
    var internal = false;

    function selectedOptions() {
      return Array.prototype.filter.call(select.options, function (o) { return o.selected; });
    }

    function chosenLabel() {
      var o = select.options[select.selectedIndex];
      return o ? o.textContent.trim() : "";
    }

    function makeRow(opt, i) {
      var row = el("div", "pick-opt", {
        role: "option",
        id: base + "-opt-" + i,
        "aria-selected": opt.selected ? "true" : "false"
      });
      if (opt.disabled) row.setAttribute("aria-disabled", "true");
      var check = el("span", "pick-check", { "aria-hidden": "true" });
      check.textContent = "✓";
      var text = el("span", "pick-label");
      var whole = opt.textContent.trim();
      var cut = whole.indexOf(ORG_SEP);
      if (cut > 0) {
        var org = el("span", "pick-org");
        org.textContent = whole.slice(0, cut);
        text.appendChild(org);
        text.appendChild(document.createTextNode(whole.slice(cut)));
      } else {
        text.textContent = whole;
      }
      // A hint is a muted line under the label in the list; chips show the label only.
      var hint = opt.getAttribute("data-hint");
      if (hint) {
        var line = el("span", "pick-hint");
        line.textContent = hint;
        text.appendChild(line);
      }
      var word = el("span", "pick-mark", { "aria-hidden": "true" });
      word.textContent = "selected";
      row.appendChild(check);
      row.appendChild(text);
      row.appendChild(word);
      var group = opt.parentNode && opt.parentNode.tagName === "OPTGROUP" ? opt.parentNode.label : "";
      rows.push({
        row: row,
        opt: opt,
        text: fold(text.textContent + " " + group),
        initial: opt.hasAttribute("data-initial")
      });
      return row;
    }

    // A blank option (no value, no text) is a required select's "nothing chosen yet": it
    // keeps the form from submitting the first real option, and is never a row.
    function blank(opt) {
      return opt.value === "" && opt.textContent.trim() === "";
    }

    // Rebuilds the listbox from the native select (its options and optgroups).
    function build() {
      rows = [];
      list.textContent = "";
      var i = 0;
      Array.prototype.forEach.call(select.children, function (child) {
        if (child.tagName === "OPTGROUP") {
          var gid = base + "-group-" + i;
          var group = el("div", "pick-group", { role: "group", "aria-labelledby": gid });
          var head = el("div", "pick-group-head", { id: gid, role: "presentation" });
          head.textContent = child.label;
          group.appendChild(head);
          Array.prototype.forEach.call(child.children, function (opt) {
            if (opt.tagName === "OPTION" && !blank(opt)) group.appendChild(makeRow(opt, i++));
          });
          list.appendChild(group);
        } else if (child.tagName === "OPTION" && !blank(child)) {
          list.appendChild(makeRow(child, i++));
        }
      });
    }

    function filter() {
      var q = typed ? fold(query.trim()) : "";
      var words = q.split(/[\s›\/]+/).filter(function (w) { return w !== ""; });
      var initialOnly = q === "" && rows.some(function (r) { return r.initial; });
      visible = [];
      rows.forEach(function (r) {
        var show;
        if (q === "") show = !initialOnly || r.initial || r.opt.selected;
        else {
          show = words.every(function (w) { return r.text.indexOf(w) !== -1; }) ||
            (hits !== null && hits[r.opt.value]);
        }
        r.row.hidden = !show;
        if (show && !r.opt.disabled) visible.push(r);
      });
      Array.prototype.forEach.call(list.querySelectorAll(".pick-group"), function (g) {
        g.hidden = !g.querySelector(".pick-opt:not([hidden])");
      });
      if (active >= visible.length) active = visible.length - 1;
      list.toggleAttribute("data-empty", !rows.some(function (r) { return !r.row.hidden; }));
      paint();
      say();
    }

    function say() {
      var text = "";
      if (!list.hidden) {
        if (searching) text = "Searching…";
        else if (failed) text = "Search failed; showing local matches";
        else if (visible.length === 0) text = "No matches";
      }
      if (status.textContent !== text) status.textContent = text;
    }

    function paint() {
      rows.forEach(function (r) {
        r.row.setAttribute("aria-selected", r.opt.selected ? "true" : "false");
        r.row.removeAttribute("data-active");
      });
      var a = visible[active];
      if (a && !list.hidden) {
        a.row.setAttribute("data-active", "");
        input.setAttribute("aria-activedescendant", a.row.id);
        var top = a.row.offsetTop;
        var bottom = top + a.row.offsetHeight;
        if (top < list.scrollTop) list.scrollTop = top;
        else if (bottom > list.scrollTop + list.clientHeight) list.scrollTop = bottom - list.clientHeight;
      } else {
        input.removeAttribute("aria-activedescendant");
      }
    }

    function chipsRender() {
      if (!multi) {
        if (document.activeElement !== input || list.hidden) input.value = chosenLabel();
        return;
      }
      chips.textContent = "";
      var chosen = selectedOptions();
      chosen.forEach(function (opt) {
        var name = opt.textContent.trim();
        var chip = el("li", "pick-chip");
        var text = el("span", "pick-chip-label");
        text.textContent = name;
        var remove = el("button", "pick-chip-remove", { type: "button", "aria-label": "Remove " + name, title: "Remove " + name });
        remove.textContent = "Remove";
        remove.disabled = select.disabled;
        remove.addEventListener("click", function () {
          opt.selected = false;
          changed();
          input.focus();
        });
        chip.appendChild(text);
        chip.appendChild(remove);
        chips.appendChild(chip);
      });
      chips.hidden = chosen.length === 0;
      count.textContent = chosen.length + " selected";
      var over = chips.scrollHeight > chips.clientHeight + 1;
      count.classList.toggle("visually-hidden", !over);
      wrap.toggleAttribute("data-overflow", over);
    }

    function fire() {
      internal = true;
      try {
        select.dispatchEvent(new Event("input", { bubbles: true }));
        select.dispatchEvent(new Event("change", { bubbles: true }));
      } finally {
        internal = false;
      }
    }

    function changed() {
      chipsRender();
      paint();
      fire();
    }

    function openList() {
      if (!list.hidden || input.disabled) return;
      list.hidden = false;
      input.setAttribute("aria-expanded", "true");
      wrap.setAttribute("data-open", "");
      if (open.indexOf(api) === -1) open.push(api);
      filter();
      if (active < 0) {
        active = 0;
        if (!multi) {
          for (var i = 0; i < visible.length; i++) if (visible[i].opt.selected) active = i;
        }
      }
      paint();
    }

    function close() {
      var i = open.indexOf(api);
      if (i !== -1) open.splice(i, 1);
      list.hidden = true;
      input.setAttribute("aria-expanded", "false");
      wrap.removeAttribute("data-open");
      active = -1;
      query = "";
      typed = false;
      hits = null;
      searching = false;
      failed = false;
      clearTimeout(timer);
      if (abort) abort.abort();
      seq++;
      if (multi) input.value = "";
      else input.value = chosenLabel();
      paint();
      say();
    }

    function move(to) {
      if (!visible.length) return;
      active = Math.max(0, Math.min(visible.length - 1, to));
      paint();
    }

    function choose(r) {
      if (!r || r.opt.disabled) return;
      if (multi) {
        r.opt.selected = !r.opt.selected;
        query = "";
        typed = false;
        input.value = "";
        filter();
        var at = visible.indexOf(r);
        if (at !== -1) active = at;
        changed();
      } else {
        var was = select.value;
        r.opt.selected = true;
        close();
        chipsRender();
        if (select.value !== was) fire();
      }
    }

    // A fetched option joins the select's optgroup of the same label (made at the end when
    // there is none), so the server's grouping shows and the group's name stays searchable.
    function groupFor(name) {
      if (!name) return select;
      for (var i = 0; i < select.children.length; i++) {
        var c = select.children[i];
        if (c.tagName === "OPTGROUP" && c.label === name) return c;
      }
      var g = document.createElement("optgroup");
      g.label = name;
      select.appendChild(g);
      return g;
    }

    function merge(html) {
      var tpl = document.createElement("template");
      tpl.innerHTML = html;
      hits = Object.create(null);
      var incoming = [];
      Array.prototype.forEach.call(tpl.content.querySelectorAll("option"), function (o) {
        var value = o.hasAttribute("value") ? o.getAttribute("value") : o.textContent;
        hits[value] = true;
        var up = o.parentNode;
        incoming.push({
          value: value,
          label: o.textContent.trim(),
          group: up && up.tagName === "OPTGROUP" ? up.label : ""
        });
      });
      // Drop earlier server results that are neither selected nor matched now.
      Array.prototype.slice.call(select.querySelectorAll("option[data-picker-fetched]")).forEach(function (o) {
        if (!o.selected && !hits[o.value]) o.remove();
      });
      var have = {};
      Array.prototype.forEach.call(select.options, function (o) { have[o.value] = true; });
      incoming.forEach(function (n) {
        if (have[n.value]) return;
        var o = document.createElement("option");
        o.value = n.value;
        o.textContent = n.label;
        o.setAttribute("data-picker-fetched", "");
        groupFor(n.group).appendChild(o);
        have[n.value] = true;
      });
      var keep = visible[active] ? visible[active].opt : null;
      build();
      filter();
      if (keep) {
        for (var i = 0; i < visible.length; i++) if (visible[i].opt === keep) active = i;
      }
      if (active < 0 && visible.length) active = 0;
      paint();
    }

    // The server's hits belong to one query: they are dropped the moment the text changes,
    // so a pending or failed request never leaves stale results choosable. Every call takes
    // a new sequence number; a response is used only while it is still the latest request
    // and its query is still what the field says.
    function search() {
      if (!src) return;
      clearTimeout(timer);
      if (abort) abort.abort();
      abort = null;
      var mine = ++seq;
      var q = query.trim();
      hits = null;
      failed = false;
      searching = q !== "";
      filter();
      if (q === "") return;
      timer = setTimeout(function () {
        if (mine !== seq) return;
        abort = window.AbortController ? new AbortController() : null;
        fetch(src + encodeURIComponent(q), {
          credentials: "same-origin",
          headers: { Accept: "text/html" },
          signal: abort ? abort.signal : undefined
        })
          .then(function (res) {
            if (!res.ok) throw new Error("HTTP " + res.status);
            return res.text();
          })
          .then(function (html) {
            if (!current(mine, q)) return;
            searching = false;
            merge(html);
          })
          .catch(function (err) {
            if (err && err.name === "AbortError") return;
            if (!current(mine, q)) return;
            searching = false;
            failed = true;
            filter();
          });
      }, DEBOUNCE_MS);
    }

    function current(mine, q) {
      return mine === seq && !list.hidden && query.trim() === q;
    }

    // An IME composes text in steps; only the committed text filters and searches.
    function typedText(e) {
      if (e && e.isComposing) return;
      query = input.value;
      typed = true;
      openList();
      active = 0;
      if (src) search();
      else filter();
    }
    input.addEventListener("input", typedText);
    input.addEventListener("compositionend", function () { typedText(null); });

    input.addEventListener("focus", function () {
      if (!multi) input.select();
    });

    input.addEventListener("click", function () {
      openList();
    });

    field.addEventListener("click", function (e) {
      if (e.target === field || e.target === chips) input.focus();
    });

    input.addEventListener("keydown", function (e) {
      // Keys inside an IME composition (Enter commits, arrows pick a candidate) are the
      // IME's, never the picker's.
      if (e.isComposing || e.keyCode === 229) return;
      var isOpen = !list.hidden;
      switch (e.key) {
        case "ArrowDown":
          e.preventDefault();
          if (!isOpen) openList();
          else move(active + 1);
          break;
        case "ArrowUp":
          e.preventDefault();
          if (!isOpen) {
            openList();
            move(visible.length - 1);
          } else move(active - 1);
          break;
        case "PageDown":
          if (!isOpen) return;
          e.preventDefault();
          move(active + PAGE);
          break;
        case "PageUp":
          if (!isOpen) return;
          e.preventDefault();
          move(active - PAGE);
          break;
        case "Home":
          if (!isOpen) return;
          e.preventDefault();
          move(0);
          break;
        case "End":
          if (!isOpen) return;
          e.preventDefault();
          move(visible.length - 1);
          break;
        case "Enter":
          if (!isOpen) return; // a closed picker lets Enter submit the form
          e.preventDefault();
          choose(visible[active]);
          break;
        case "Escape":
          if (isOpen) {
            e.preventDefault();
            e.stopPropagation();
            close();
          } else if (input.value !== (multi ? "" : chosenLabel())) {
            e.preventDefault();
            close();
          }
          break;
        case "Backspace":
          if (multi && input.value === "") {
            var chosen = selectedOptions();
            if (chosen.length) {
              e.preventDefault();
              chosen[chosen.length - 1].selected = false;
              changed();
            }
          }
          break;
        case "Tab":
          close();
          break;
      }
    });

    // Keep focus in the text field while the pointer is in the popup.
    list.addEventListener("mousedown", function (e) { e.preventDefault(); });
    list.addEventListener("click", function (e) {
      var row = e.target.closest ? e.target.closest(".pick-opt") : null;
      if (!row) return;
      for (var i = 0; i < visible.length; i++) {
        if (visible[i].row === row) {
          active = i;
          choose(visible[i]);
          if (multi) input.focus();
          return;
        }
      }
    });
    list.addEventListener("mousemove", function (e) {
      var row = e.target.closest ? e.target.closest(".pick-opt") : null;
      if (!row || row.hasAttribute("data-active")) return;
      for (var i = 0; i < visible.length; i++) {
        if (visible[i].row === row) {
          active = i;
          paint();
          return;
        }
      }
    });

    wrap.addEventListener("focusout", function (e) {
      if (e.relatedTarget && wrap.contains(e.relatedTarget)) return;
      if (!list.hidden) close();
    });

    // Someone else changed the select (a script, a form reset): show it.
    function resync() {
      build();
      chipsRender();
      if (!list.hidden) filter();
    }
    select.addEventListener("change", function () {
      if (!internal) resync();
    });
    if (select.form) {
      select.form.addEventListener("reset", function () { setTimeout(resync, 0); });
    }
    // The search text is never a value: its own `change` (on leaving the field after typing)
    // stays here, so a form or row that saves on change hears only real choices (fire()).
    input.addEventListener("change", function (e) { e.stopPropagation(); });
    // Form validation reports on the hidden select; send the person to the text field.
    select.addEventListener("invalid", function () { input.focus(); });

    var api = { wrap: wrap, close: close };
    build();
    chipsRender();
  }

  function enhanceIn(root) {
    var scope = root && root.querySelectorAll ? root : document;
    if (scope.matches && scope.matches("select[data-picker]")) enhance(scope);
    Array.prototype.forEach.call(scope.querySelectorAll("select[data-picker]"), enhance);
  }

  // A press outside an open picker closes it.
  document.addEventListener("pointerdown", function (e) {
    open.slice().forEach(function (p) {
      if (!p.wrap.isConnected || !p.wrap.contains(e.target)) p.close();
    });
  });

  document.addEventListener("htmx:load", function (e) { enhanceIn(e.target); });
  document.addEventListener("htmx:afterSettle", function (e) { enhanceIn(e.target); });
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", function () { enhanceIn(document); });
  } else {
    enhanceIn(document);
  }
})();
