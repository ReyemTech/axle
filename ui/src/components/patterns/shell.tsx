import type { ReactNode } from "react";

/**
 * The app frame: the navy top bar and the page. A stub until the shell step (1) brings the
 * scope picker, counters, theme and density, and the event stream.
 */
export function Shell({ children }: { children: ReactNode }) {
  return (
    <div className="min-h-screen bg-ground text-ink">
      <header className="flex h-11 items-center gap-lg bg-bar px-lg text-bar-text">
        <a href="/ui/" className="font-display text-emphasis text-bar-text">
          Axle
        </a>
        <span className="text-meta text-bar-muted">React preview</span>
      </header>
      <main className="@container mx-auto flex max-w-6xl flex-col gap-lg p-md sm:p-lg">
        {children}
      </main>
    </div>
  );
}
