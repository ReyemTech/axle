import type { ReactNode } from "react";

/** A page's title, an optional line under it, and its actions on the right. */
export function PageHead({
  title,
  meta,
  actions,
}: {
  title: string;
  meta?: ReactNode;
  actions?: ReactNode;
}) {
  return (
    <header className="flex flex-wrap items-end justify-between gap-md border-b border-rule pb-md">
      <div className="flex flex-col gap-xs">
        <h1 className="font-display text-page-title">{title}</h1>
        {meta ? <p className="text-meta text-muted">{meta}</p> : null}
      </div>
      {actions ? <div className="flex flex-wrap gap-sm">{actions}</div> : null}
    </header>
  );
}
