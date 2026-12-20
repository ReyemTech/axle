// Chat (/ui/chat, src/ui/chat.rs): keeps the newest message in view, sends on Enter
// (Shift+Enter adds a line), grows the text box as you type, keeps the reading position
// when older messages load, keeps a draft per agent, and opens the agent list as a sheet
// on a phone. Everything works without it: the form posts and the list is /ui/chat.
(function () {
  "use strict";

  var DRAFT = "axl-chat-draft:";
  var NARROW = "(max-width: 820px)";

  function log() {
    return document.getElementById("chat-log");
  }

  function atBottom(el) {
    return el.scrollHeight - el.scrollTop - el.clientHeight < 80;
  }

  function toBottom() {
    var el = log();
    if (el) el.scrollTop = el.scrollHeight;
  }

  function grow(t) {
    t.style.height = "auto";
    t.style.height = Math.min(t.scrollHeight, 200) + "px";
  }

  function store(key, value) {
    try {
      if (value) localStorage.setItem(key, value);
      else localStorage.removeItem(key);
    } catch (e) {
      /* private mode: drafts are not kept */
    }
  }

  function draftKey(form) {
    return DRAFT + form.getAttribute("data-chat-draft");
  }

  // Where two pages meet, a day separator or a message can come twice: keep the first.
  function dedupe() {
    var el = log();
    if (!el) return;
    var seen = {};
    el.querySelectorAll("[data-msg-id]").forEach(function (m) {
      var id = m.getAttribute("data-msg-id");
      if (seen[id]) m.remove();
      else seen[id] = true;
    });
    if (el.querySelector("[data-msg-id]")) {
      el.querySelectorAll(".chat-none").forEach(function (n) {
        n.remove();
      });
    }
    // Quick replies go once you have written after the question.
    var mine = el.querySelectorAll(".chat-msg.is-mine");
    var lastMine = mine.length ? mine[mine.length - 1] : null;
    if (lastMine) {
      el.querySelectorAll(".chat-options").forEach(function (f) {
        if (f.compareDocumentPosition(lastMine) & Node.DOCUMENT_POSITION_FOLLOWING) f.remove();
      });
    }
    var day = null;
    el.querySelectorAll(".chat-day, .chat-msg").forEach(function (n) {
      if (n.classList.contains("chat-day")) {
        if (n.getAttribute("data-day") === day) n.remove();
        else day = n.getAttribute("data-day");
      }
    });
  }

  // The chat fits the viewport below the top bar (whose height wraps on a phone): the
  // log scrolls, the input bar stays on screen, also over the iOS keyboard, which shrinks
  // the visual viewport but not `100dvh`.
  function fit() {
    var chat = document.querySelector(".chat");
    if (!chat) return;
    var vv = window.visualViewport;
    // Pinch-zoom shrinks the visual viewport too: keep the layout height then.
    var height = vv && vv.scale === 1 ? vv.height : window.innerHeight;
    var top = chat.getBoundingClientRect().top + window.scrollY;
    var pad = parseFloat(getComputedStyle(document.getElementById("main")).paddingBottom) || 0;
    chat.style.setProperty("--chat-fit", Math.max(320, height - top - pad) + "px");
  }
  window.addEventListener("resize", fit);
  // The banners above the page and the wrapping top bar move the chat after load.
  if (window.ResizeObserver) new ResizeObserver(fit).observe(document.body);
  if (window.visualViewport) window.visualViewport.addEventListener("resize", fit);

  function init() {
    fit();
    var form = document.querySelector("[data-chat-form]");
    if (form && !form.hasAttribute("data-chat-ready")) {
      form.setAttribute("data-chat-ready", "");
      var body = form.querySelector("[data-chat-body]");
      var saved = null;
      try {
        saved = localStorage.getItem(draftKey(form));
      } catch (e) {
        saved = null;
      }
      if (saved && !body.value) body.value = saved;
      grow(body);
    }
    toBottom();
  }

  document.addEventListener("DOMContentLoaded", init);
  document.addEventListener("htmx:afterSettle", function (e) {
    if (e.target && e.target.id === "main") init();
  });

  document.addEventListener("input", function (e) {
    var t = e.target;
    if (t.matches && t.matches("[data-chat-body]")) {
      grow(t);
      store(draftKey(t.form), t.value);
    } else if (t.matches && t.matches("[data-chat-search]")) {
      var q = t.value.trim().toLowerCase();
      document.querySelectorAll("[data-chat-row]").forEach(function (r) {
        var label = (r.getAttribute("data-label") || "").toLowerCase();
        r.hidden = q !== "" && label.indexOf(q) === -1;
      });
    }
  });

  document.addEventListener("keydown", function (e) {
    var t = e.target;
    if (!t.matches || !t.matches("[data-chat-body]")) return;
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing && !e.ctrlKey && !e.metaKey) {
      e.preventDefault();
      if (t.value.trim()) t.form.requestSubmit();
    }
  });

  // Older messages: keep the message you were reading where it was.
  var fromBottom = null;
  var follow = false;
  document.addEventListener("htmx:beforeRequest", function (e) {
    var el = log();
    if (!el) return;
    if (e.target.matches && e.target.matches("[data-chat-older]")) {
      fromBottom = el.scrollHeight - el.scrollTop;
    } else if (e.target.id === "chat-poll") {
      follow = atBottom(el);
    }
  });
  document.addEventListener("htmx:afterSettle", function (e) {
    fit();
    var el = log();
    if (!el) return;
    dedupe();
    if (fromBottom !== null) {
      el.scrollTop = el.scrollHeight - fromBottom;
      fromBottom = null;
    } else if (e.target === el && follow) {
      toBottom();
      follow = false;
    }
  });

  // Sent: clear the box and its draft, unless you went on typing while it was sent (then
  // what you typed since stays, box and draft), and follow the conversation.
  var sending = {};
  document.addEventListener("htmx:beforeRequest", function (e) {
    var form = e.target;
    if (form.matches && form.matches("[data-chat-form]")) {
      sending[draftKey(form)] = form.querySelector("[data-chat-body]").value;
    }
  });
  document.addEventListener("htmx:afterRequest", function (e) {
    var form = e.target;
    if (!form.matches || !form.matches("[data-chat-form]")) return;
    var key = draftKey(form);
    var sent = sending[key];
    delete sending[key];
    if (!e.detail.successful) return;
    var body = form.querySelector("[data-chat-body]");
    if (body.value === sent) {
      body.value = "";
      grow(body);
      store(key, "");
    }
    follow = true;
  });

  // On a phone the agent list is a sheet over the conversation.
  document.addEventListener("click", function (e) {
    var open = e.target.closest && e.target.closest("[data-chat-switcher]");
    var close = e.target.closest && e.target.closest("[data-chat-switcher-close]");
    var chat = document.querySelector(".chat.has-peer");
    if (!chat) return;
    if (open && window.matchMedia(NARROW).matches) {
      e.preventDefault();
      chat.setAttribute("data-switcher", "open");
      var search = chat.querySelector("[data-chat-search]");
      if (search) search.focus();
    } else if (close) {
      chat.removeAttribute("data-switcher");
      var sw = chat.querySelector("[data-chat-switcher]");
      if (sw) sw.focus();
    }
  });
  document.addEventListener("keydown", function (e) {
    var chat = document.querySelector(".chat[data-switcher=open]");
    if (chat && e.key === "Escape") chat.removeAttribute("data-switcher");
  });
})();
