// The Timeline panel's zoomable chart (templates/_timeline.html, ui::timeline). It reads the
// spans table's rows (`data-start`/`data-end` in RFC 3339, `data-open`, `data-point`, and the
// words in each cell) and draws them as a hand-written SVG over the hidden
// `[data-timeline-chart]` figure, which it then shows. The table stays the complete record;
// without this script the chart and its controls are simply absent. Zoom and pan are plain
// buttons (and arrow/plus/minus keys while the plot is focused) that redraw at once: nothing
// animates, so reduced motion needs no special case. Colours are CSS tokens (app.css), and
// geometry is set as SVG attributes, never `style=` (strict CSP).
(() => {
  "use strict";
  const NS = "http://www.w3.org/2000/svg";
  const ROW = 20;
  const AXIS = 22;
  const MIN_WINDOW = 10e3;
  // Tick steps, in ms: the first that leaves ~90px a label wins.
  const STEPS = [1, 5, 15, 30, 60, 300, 900, 1800, 3600, 10800, 21600, 43200, 86400, 172800, 604800, 2592000]
    .map((s) => s * 1000);
  // The window each task's chart shows, kept across the panel's live refreshes.
  const views = new Map();
  const charts = new WeakMap();
  // The chart control that had focus when htmx swapped its panel ({task, act}); the new chart
  // gives it back, so a live refresh never drops the keyboard to the page.
  let refocus = null;

  const svg = (name, attrs, parent) => {
    const n = document.createElementNS(NS, name);
    for (const k in attrs) n.setAttribute(k, attrs[k]);
    parent?.appendChild(n);
    return n;
  };
  const pad = (n) => String(n).padStart(2, "0");
  // UTC, like the table's times.
  const day = (d) => `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}`;
  const clock = (d, secs) =>
    `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}${secs ? `:${pad(d.getUTCSeconds())}` : ""}`;
  // The same words as the server's duration_words: its two largest units.
  const duration = (ms) => {
    const s = Math.round(ms / 1000);
    if (s >= 86400) return `${Math.floor(s / 86400)}d ${Math.floor(s / 3600) % 24}h`;
    if (s >= 3600) return `${Math.floor(s / 3600)}h ${Math.floor(s / 60) % 60}m`;
    if (s >= 60) return `${Math.floor(s / 60)}m ${s % 60}s`;
    return `${s}s`;
  };

  function rowsOf(body) {
    return [...body.querySelectorAll(".timeline-rows tbody tr[data-start]")]
      .map((tr) => {
        const text = (sel) => tr.querySelector(sel)?.textContent.trim() ?? "";
        const start = Date.parse(tr.dataset.start);
        const end = Date.parse(tr.dataset.end);
        return {
          start,
          end: Math.max(start, Number.isNaN(end) ? start : end),
          open: tr.hasAttribute("data-open"),
          point: tr.hasAttribute("data-point"),
          label: [text(".short-id"), text(".lane-word"), text(".timeline-kind"), text(".timeline-label")]
            .filter(Boolean)
            .join(" · "),
          full: tr.textContent.replace(/\s+/g, " ").trim(),
        };
      })
      .filter((r) => !Number.isNaN(r.start));
  }

  // Keep [a, b] inside the whole range, no wider than it and no narrower than MIN_WINDOW.
  function clamp(c, a, b) {
    const w = Math.min(Math.max(b - a, MIN_WINDOW), c.max - c.min);
    a = Math.min(Math.max(a, c.min), c.max - w);
    return [a, a + w];
  }

  function act(c, what) {
    const [a, b] = c.view;
    const w = b - a;
    const mid = (a + b) / 2;
    const next = {
      in: [mid - w / 4, mid + w / 4],
      out: [mid - w, mid + w],
      earlier: [a - w / 4, b - w / 4],
      later: [a + w / 4, b + w / 4],
      reset: [c.min, c.max],
    }[what];
    if (!next) return false;
    c.view = clamp(c, next[0], next[1]);
    if (c.view[0] === c.min && c.view[1] === c.max) views.delete(c.task);
    else views.set(c.task, c.view);
    draw(c);
    return true;
  }

  function draw(c) {
    const [a, b] = c.view;
    const width = Math.max(c.plot.clientWidth, 320);
    const label = Math.min(240, Math.round(width * 0.4));
    const plotW = width - label - 8;
    const x = (t) => label + ((t - a) / (b - a)) * plotW;
    const step = STEPS.find((s) => (b - a) / s <= plotW / 90) ?? STEPS[STEPS.length - 1];
    const ticks = [];
    for (let t = Math.ceil(a / step) * step; t <= b; t += step) ticks.push(t);

    const secs = b - a < 3600e3;
    c.range.textContent =
      `Showing ${day(new Date(a))} ${clock(new Date(a), secs)} to ${day(new Date(b))} ${clock(new Date(b), secs)} UTC` +
      ` (${duration(b - a)}${a === c.min && b === c.max ? ", every span" : ""})`;

    // The plot's own SVGs are presentation: the table below names every span to a screen reader.
    const axis = svg("svg", { width, height: AXIS, "aria-hidden": "true", class: "timeline-axis" });
    svg("line", { x1: label, x2: width - 8, y1: AXIS - 0.5, y2: AXIS - 0.5, class: "axis" }, axis);
    let lastDay = "";
    for (const t of ticks) {
      const d = new Date(t);
      const dd = day(d);
      const text = step >= 86400e3 ? dd.slice(5) : (dd !== lastDay ? `${dd.slice(5)} ` : "") + clock(d, step < 60e3);
      svg("line", { x1: x(t), x2: x(t), y1: AXIS - 5, y2: AXIS, class: "axis" }, axis);
      // A label that would run past either edge is left off; its tick and grid line stay.
      if (x(t) - label < 30 || width - x(t) < 50) continue;
      lastDay = dd;
      svg("text", { x: x(t), y: AXIS - 8, "text-anchor": "middle", class: "tick" }, axis).textContent = text;
    }

    const height = c.rows.length * ROW;
    const body = svg("svg", { width, height, "aria-hidden": "true" });
    for (const t of ticks) svg("line", { x1: x(t), x2: x(t), y1: 0, y2: height, class: "grid" }, body);
    const chars = Math.floor(label / 7);
    c.rows.forEach((r, i) => {
      const y = i * ROW;
      const g = svg("g", {}, body);
      svg("title", {}, g).textContent = r.full;
      const shown = r.end >= a && r.start <= b;
      const name = r.label.length > chars ? `${r.label.slice(0, chars - 1)}…` : r.label;
      svg("text", { x: 0, y: y + 14, class: shown ? "" : "outside" }, g).textContent = name;
      if (!shown) return;
      if (r.point) {
        svg("rect", { x: x(r.start) - 1, y: y + 3, width: 2, height: 14, class: "bar" }, g);
        return;
      }
      const x1 = x(Math.max(r.start, a));
      const x2 = x(Math.min(r.end, b));
      svg("rect", { x: x1, y: y + 5, width: Math.max(2, x2 - x1), height: 10, class: r.open ? "bar open" : "bar" }, g);
    });

    const scroll = document.createElement("div");
    scroll.className = "timeline-plot-rows";
    scroll.appendChild(body);
    const keep = c.plot.querySelector(".timeline-plot-rows")?.scrollTop ?? 0;
    c.plot.replaceChildren(axis, scroll);
    scroll.scrollTop = keep;
  }

  function enhance() {
    document.querySelectorAll("[data-timeline-chart][hidden]").forEach((fig) => {
      const body = fig.closest("[data-timeline]");
      const rows = body && rowsOf(body);
      if (!rows?.length) return;
      let min = Math.min(...rows.map((r) => r.start));
      let max = Math.max(...rows.map((r) => r.end));
      if (max - min < MIN_WINDOW) {
        min -= MIN_WINDOW / 2;
        max += MIN_WINDOW / 2;
      }
      const c = {
        task: body.dataset.task,
        rows,
        min,
        max,
        plot: fig.querySelector(".timeline-plot"),
        range: fig.querySelector(".timeline-range"),
      };
      const kept = views.get(c.task);
      c.view = kept ? clamp(c, kept[0], kept[1]) : [min, max];
      charts.set(fig, c);
      fig.hidden = false;
      draw(c);
      if (refocus?.task === c.task) {
        const sel = refocus.act ? `button[data-act="${refocus.act}"]` : ".timeline-plot";
        refocus = null;
        fig.querySelector(sel)?.focus({ preventScroll: true });
      }
      fig.querySelectorAll("button[data-act]").forEach((btn) =>
        btn.addEventListener("click", () => act(c, btn.dataset.act)),
      );
      // Keys act only while the plot has focus; Tab and modified keys pass through.
      c.plot.addEventListener("keydown", (e) => {
        if (e.ctrlKey || e.metaKey || e.altKey) return;
        const what = { ArrowLeft: "earlier", ArrowRight: "later", "+": "in", "=": "in", "-": "out", "0": "reset", Home: "reset" }[e.key];
        if (what && act(c, what)) e.preventDefault();
      });
    });
  }

  document.addEventListener("htmx:beforeSwap", (e) => {
    const el = document.activeElement;
    const fig = el?.closest("[data-timeline-chart]");
    if (fig && e.detail.target?.contains(fig)) {
      refocus = { task: fig.closest("[data-timeline]")?.dataset.task, act: el.dataset.act ?? null };
    }
  });
  enhance();
  document.addEventListener("htmx:load", enhance);
  let pending = false;
  window.addEventListener("resize", () => {
    if (pending) return;
    pending = true;
    requestAnimationFrame(() => {
      pending = false;
      document.querySelectorAll("[data-timeline-chart]:not([hidden])").forEach((fig) => {
        const c = charts.get(fig);
        if (c) draw(c);
      });
    });
  });
})();
