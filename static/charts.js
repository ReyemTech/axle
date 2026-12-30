// The Metrics page's charts, drawn with the vendored uPlot (static/uplot.min.js). Each
// `[data-chart]` element (`spark`, `bars`, `stack` or `lines`) carries its JSON
// `data-labels` and either `data-series` (`[{name, color, values}]`) or one series as
// `data-values` and `data-color`; values are null for no value, and `data-unit` is `rate`,
// `duration` in seconds or `count`. A colour is a theme token (`chart-1`..`chart-6`,
// `sig-red`, `sig-green`, `muted`, `text`), re-read on a theme change. The page says everything in
// text too (aria-label, legends, tables), so without this script the charts are simply
// absent.
(() => {
  "use strict";
  if (typeof uPlot !== "function") return;

  const plots = new Map();
  // The least vertical distance, in CSS px, between two line end labels.
  const LABEL_GAP = 12;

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
    let labels, series;
    try {
      labels = JSON.parse(el.dataset.labels);
      series = el.dataset.series
        ? JSON.parse(el.dataset.series)
        : [{ name: "", color: el.dataset.color, values: JSON.parse(el.dataset.values) }];
    } catch {
      return;
    }
    const unit = el.dataset.unit;
    const kind = el.dataset.chart;
    const spark = kind === "spark";
    const ink = token("--text");
    const muted = token("--muted");
    const rule = token("--rule");
    const colour = (c) => token(`--${c || "chart-1"}`) || ink;
    const font = `12px ${getComputedStyle(document.body).fontFamily}`;
    const x = labels.map((_, i) => i);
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
    // What the axes take from the width: the y axis (durations read "115d 17h", wider than
    // a count or a rate) and the right padding (lines are named past their ends).
    const yAxis = unit === "duration" ? 80 : 64;
    const padRight = kind === "lines" ? 40 : 16;
    // Category labels wrapped onto lines that fit a period's share of the plot, at about
    // 7 px a character (uPlot draws "\n" as a new line). Where even wrapped labels are
    // wider than that share, every step-th is drawn, counted back from the newest; a few
    // categories (the stage bars) keep every label.
    const per = (width - yAxis - padRight) / labels.length;
    const MIN_SLOT = 3;
    const slot = Math.max(Math.floor(per / 7), MIN_SLOT);
    const ticks = labels.map((l) =>
      l.split(" ").reduce((lines, w) => {
        const last = lines.length - 1;
        if (last >= 0 && (lines[last] + " " + w).length <= slot) lines[last] += " " + w;
        else lines.push(w);
        return lines;
      }, []).join("\n"),
    );
    const widest = Math.max(...ticks.flatMap((t) => t.split("\n").map((l) => l.length))) * 7 + 6;
    const step = labels.length <= 8 ? 1 : Math.max(1, Math.ceil(widest / per));
    const shown = x.filter((i) => (x.length - 1 - i) % step === 0);

    // What uPlot draws: stacked bars are each series' running total, drawn top first so
    // the lower ones paint over them.
    let drawn = series.map((s) => ({ ...s, data: s.values }));
    if (kind === "stack") {
      const sums = x.map(() => 0);
      drawn = series
        .map((s) => ({
          ...s,
          data: s.values.map((v, i) => (sums[i] += v ?? 0)),
        }))
        .reverse();
    }
    const bars = kind === "bars" || kind === "stack";
    const plotted = drawn.map((s) => {
      const c = colour(s.color);
      if (bars) {
        return {
          stroke: c,
          fill: c,
          paths: uPlot.paths.bars({ size: [0.6, 48] }),
          points: { show: false },
        };
      }
      // A value with none either side draws no line, so it gets a dot. Empty periods stay
      // gaps: they mean no data, not zero.
      const isolated = x.filter(
        (i) => s.data[i] != null && s.data[i - 1] == null && s.data[i + 1] == null,
      );
      return {
        stroke: c,
        width: spark ? 1.5 : 2,
        spanGaps: false,
        points: {
          show: false,
          size: 5,
          stroke: c,
          fill: c,
          filter: () => (isolated.length ? isolated : null),
        },
      };
    });

    const axis = { stroke: muted, font, ticks: { stroke: rule }, grid: { show: false } };
    const opts = {
      width,
      height,
      legend: { show: false },
      padding: spark ? [4, 4, 4, 4] : [8, padRight, 0, 0],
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
              splits: () => shown,
              values: (_, s) => s.map((i) => ticks[i]),
              size: 20 + 15 * Math.max(...ticks.map((t) => t.split("\n").length)),
            },
            {
              ...axis,
              grid: { stroke: rule, width: 1 },
              // A count has no half steps; the filter drops them (null splits draw nothing).
              ...(unit === "count" && {
                filter: (_, splits) => splits.map((v) => (Number.isInteger(v) ? v : null)),
              }),
              values: (_, ticks) => ticks.map((v) => (v == null ? null : words(unit, v))),
              size: yAxis,
            },
          ],
      series: [{}, ...plotted],
      hooks: {
        setCursor: [
          (u) => {
            const i = u.cursor.idx;
            if (i == null) {
              readout.textContent = "";
              return;
            }
            const said = series.map((s) =>
              series.length > 1
                ? `${s.name} ${words(unit, s.values[i])}`
                : words(unit, s.values[i]),
            );
            readout.textContent = `${labels[i]}: ${said.join(", ")}`;
          },
        ],
        // Lines are named at their ends, so no colour has to be matched to the legend.
        draw:
          kind === "lines"
            ? [
                (u) => {
                  const ctx = u.ctx;
                  ctx.save();
                  ctx.font = `${Math.round(12 * devicePixelRatio)}px ${getComputedStyle(document.body).fontFamily}`;
                  ctx.fillStyle = ink;
                  ctx.textBaseline = "middle";
                  ctx.textAlign = "left";
                  const ends = [];
                  drawn.forEach((s) => {
                    let i = s.data.length - 1;
                    while (i >= 0 && s.data[i] == null) i--;
                    if (i < 0) return;
                    ends.push({
                      name: s.name,
                      px: u.valToPos(i, "x", true) + 6 * devicePixelRatio,
                      py: u.valToPos(s.data[i], "y", true),
                    });
                  });
                  // Equal or close ends would overprint: bottom first, lift each label
                  // clear of the one below (y max x 1.1 leaves headroom above).
                  ends.sort((a, b) => b.py - a.py);
                  let below = Infinity;
                  for (const e of ends) {
                    e.py = Math.min(e.py, below - LABEL_GAP * devicePixelRatio);
                    below = e.py;
                    ctx.fillText(e.name, e.px, e.py);
                  }
                  ctx.restore();
                },
              ]
            : [],
      },
    };
    plots.set(el, {
      plot: new uPlot(opts, [x, ...drawn.map((s) => s.data)], el),
      width,
    });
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
