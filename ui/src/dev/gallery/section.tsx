import type { ReactNode } from "react";

export function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="flex flex-col gap-sm rounded-lg border border-card-border bg-card p-md">
      <h2 className="text-label text-muted uppercase">{title}</h2>
      <div className="flex flex-wrap items-end gap-md">{children}</div>
    </section>
  );
}
