import type { ReactNode } from "react";

/** What an empty list says: what would be here, and the one action that fills it. */
export function EmptyState({
  title,
  body,
  action,
}: {
  title: string;
  body?: ReactNode;
  action?: ReactNode;
}) {
  return (
    <section className="flex flex-col items-start gap-sm rounded-lg border border-dashed border-rule-strong bg-band p-lg">
      <h2 className="text-title">{title}</h2>
      {body ? <p className="text-body text-muted">{body}</p> : null}
      {action}
    </section>
  );
}
