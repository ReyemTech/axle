// Shared looks of the floating parts: a card with a border and no shadow (DESIGN.md).
export const popupClass = "rounded-lg border border-card-border bg-card text-ink outline-none";
export const backdropClass = "fixed inset-0 z-40 bg-ink/40";
export const itemClass =
  "flex cursor-pointer items-center gap-sm rounded-sm px-sm py-(--row-py) text-body outline-none select-none data-disabled:opacity-55 data-highlighted:bg-selection";
export const listClass = "max-h-(--available-height) min-w-(--anchor-width) overflow-y-auto p-xs";
