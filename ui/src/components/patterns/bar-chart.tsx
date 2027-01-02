export interface Bar {
  key: string;
  /** The bar's name, under it when there is room and in its accessible text. */
  label: string;
  value: number;
}

/**
 * Vertical bars against the largest value, drawn in SVG that stretches to its container
 * (no library, no inline style). The amount is never colour alone: the chart's name sums
 * it, and the page shows every bar's figures in words beside it (no hover-only detail).
 */
export function BarChart({ label, bars }: { label: string; bars: Bar[] }) {
  const max = Math.max(0, ...bars.map((b) => b.value));
  const width = Math.max(1, bars.length) * 10;
  const height = 100;
  return (
    <figure className="flex flex-col gap-xs rounded-lg border border-card-border bg-card p-md">
      <svg
        role="img"
        aria-label={label}
        viewBox={`0 0 ${width} ${height}`}
        preserveAspectRatio="none"
        className="h-40 w-full text-ink"
      >
        {bars.map((b, i) => {
          const h = max > 0 ? Math.max(b.value > 0 ? 1 : 0, (b.value / max) * height) : 0;
          return (
            <rect
              key={b.key}
              x={i * 10 + 1}
              y={height - h}
              width={8}
              height={h}
              className="fill-current"
            />
          );
        })}
      </svg>
      {bars.length > 0 ? (
        <figcaption className="flex justify-between text-meta text-muted">
          <span>{bars[0]?.label}</span>
          <span>{bars.at(-1)?.label}</span>
        </figcaption>
      ) : null}
    </figure>
  );
}
