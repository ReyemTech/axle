// The Metrics page's charts, drawn with the vendored uPlot (static/uplot.min.js). Each
// `[data-chart]` element (`spark` or `bars`) carries its JSON `data-labels` and
// `data-values` (null for no value) and a `data-unit` (`rate`, `duration` in seconds or
// `count`). The page says everything in text too (aria-label, tables), so without this
// script the charts are simply absent. Colours are the theme's ink tokens, re-read on a
// theme change.
(() => {
  "use strict";
  if (typeof uPlot !== "function") return;

  const plots = new Map();

  // The same words as the server's duration_words: its two largest units.
  const duration = (s) => {
    s = Math.round(s);
    if (s >= 86400) return `${Math.floor(s / 86400)}d ${Math.floor(s / 3600) % 24}h`;
    if (s >= 3600) return `${Math.floor(s / 3600)}h ${Math.floor(s / 60) % 60}m`;
    if (s >= 60) return `${Math.floor(s / 60)}m ${s % 60}s`;
    return `${s}s`;
  };
  const words = (unit, v) => {
    if (v == null) return "No samples";
    if (unit === "duration") return duration(v);
    if (unit === "rate") return v.toFixed(1);
    return String(Math.round(v));
  };
  const token = (name) =>
    getComputedStyle(document.documentElement).getPropertyValue(name).trim();

  function draw(el) {
    plots.get(el)?.plot.destroy();
    let labels, values;
    try {
      labels = JSON.parse(el.dataset.labels);
      values = JSON.parse(el.dataset.values);
    } catch {
      return;
    }
    const unit = el.dataset.unit;
    const spark = el.dataset.chart === "spark";
    const ink = token("--text");
    const muted = token("--muted");
    const rule = token("--rule");
    const font = `12px ${getComputedStyle(document.body).fontFamily}`;
    const x = labels.map((_, i) => i);
    // A week with a value but none either side draws no line, so it gets a dot. Empty
    // weeks stay gaps: they mean no data, not zero.
    const isolated = x.filter(
      (i) => values[i] != null && values[i - 1] == null && values[i + 1] == null,
    );
    const width = Math.max(el.clientWidth, 120);
    const height = spark ? 40 : 160;
    // The hovered point in words; the aria-label already says every value.
    let readout = el.nextElementSibling;
    if (!readout?.classList.contains("chart-readout")) {
      readout = document.createElement("p");
      readout.className = "chart-readout";
      readout.setAttribute("aria-hidden", "true");
      el.after(readout);
    }
    readout.textContent = "";
    // Category labels wrapped onto lines that fit a slot (uPlot draws "\n" as a new line).
    const slot = Math.max(Math.floor(width / labels.length / 7), 6);
    const ticks = labels.map((l) =>
      l.split(" ").reduce((lines, w) => {
        const last = lines.length - 1;
        if (last >= 0 && (lines[last] + " " + w).length <= slot) lines[last] += " " + w;
        else lines.push(w);
        return lines;
      }, []).join("\n"),
    );
    const axis = { stroke: muted, font, ticks: { stroke: rule }, grid: { show: false } };
    const opts = {
      width,
      height,
      legend: { show: false },
      padding: spark ? [4, 4, 4, 4] : [8, 16, 0, 0],
      select: { show: false },
      cursor: { y: false, drag: { x: false, y: false }, points: { show: spark } },
      scales: {
        x: { time: false, range: spark ? undefined : [-0.5, labels.length - 0.5] },
        y: { range: (_, __, max) => [0, max > 0 ? max * 1.1 : 1] },
      },
      axes: spark
        ? [{ show: false }, { show: false }]
        : [
            {
              ...axis,
              splits: () => x,
              values: () => ticks,
              size: 20 + 15 * Math.max(...ticks.map((t) => t.split("\n").length)),
            },
            {
              ...axis,
              grid: { stroke: rule, width: 1 },
              values: (_, ticks) => ticks.map((v) => words(unit, v)),
              size: 64,
            },
          ],
      series: [
        {},
        spark
          ? {
              stroke: ink,
              width: 1.5,
              spanGaps: false,
              points: {
                show: false,
                size: 5,
                stroke: ink,
                fill: ink,
                filter: () => (isolated.length ? isolated : null),
              },
            }
          : {
              stroke: ink,
              fill: ink,
              paths: uPlot.paths.bars({ size: [0.6, 48] }),
              points: { show: false },
            },
      ],
      hooks: {
        setCursor: [
          (u) => {
            const i = u.cursor.idx;
            readout.textContent =
              i == null ? "" : `${labels[i]}: ${words(unit, values[i])}`;
          },
        ],
      },
    };
    plots.set(el, { plot: new uPlot(opts, [x, values], el), width });
  }

  const sized = new ResizeObserver((entries) => {
    for (const { target } of entries) {
      const p = plots.get(target);
      if (p && Math.abs(target.clientWidth - p.width) > 1) draw(target);
    }
  });

  function scan(root) {
    for (const [el, p] of plots) {
      if (!el.isConnected) {
        p.plot.destroy();
        sized.unobserve(el);
        plots.delete(el);
      }
    }
    for (const el of root.querySelectorAll("[data-chart]")) {
      if (plots.has(el)) continue;
      draw(el);
      sized.observe(el);
    }
  }
  const redrawAll = () => plots.forEach((_, el) => draw(el));

  scan(document);
  document.addEventListener("htmx:load", (e) => scan(e.detail.elt));
  new MutationObserver(redrawAll).observe(document.documentElement, {
    attributes: true,
    attributeFilter: ["data-theme"],
  });
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", redrawAll);
})();
