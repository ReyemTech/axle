export interface Stat {
  label: string;
  value: string;
  /** The exact figure, in words under the value (never a hover-only title). */
  detail?: string;
}

/** A row of labelled figures (the classic counters): two columns on a phone. */
export function StatGrid({ label, stats }: { label: string; stats: Stat[] }) {
  return (
    <dl
      aria-label={label}
      className="grid grid-cols-2 gap-sm @min-[40rem]:grid-cols-[repeat(auto-fill,minmax(10rem,1fr))]"
    >
      {stats.map((s) => (
        <div
          key={s.label}
          className="flex flex-col gap-xs rounded-lg border border-card-border bg-card p-md"
        >
          <dt className="text-label text-muted uppercase">{s.label}</dt>
          <dd className="font-display text-headline tabular-nums">{s.value}</dd>
          {s.detail ? <dd className="text-meta text-muted tabular-nums">{s.detail}</dd> : null}
        </div>
      ))}
    </dl>
  );
}
