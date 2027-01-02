// Shared looks of the floating layers (DESIGN.md): the Overlay surface with a Rule Strong
// border and the one `overlay` elevation (The Flat Page Rule). Nothing on the page itself
// takes a shadow.
// Enter and exit on motion.fast: a fade plus a 4px slide toward the anchor, no zoom.
export const popupClass =
  "rounded-lg border border-rule-strong bg-overlay text-ink shadow-(--overlay-shadow) outline-none [transition:opacity_var(--motion-fast),translate_var(--motion-fast)] data-ending-style:opacity-0 data-starting-style:opacity-0 data-[side=bottom]:data-ending-style:-translate-y-1 data-[side=bottom]:data-starting-style:-translate-y-1 data-[side=top]:data-ending-style:translate-y-1 data-[side=top]:data-starting-style:translate-y-1";
export const backdropClass =
  "fixed inset-0 z-40 bg-ink/40 [transition:opacity_var(--motion-fast)] data-ending-style:opacity-0 data-starting-style:opacity-0";
export const itemClass =
  "flex cursor-pointer items-center gap-sm rounded-sm px-sm py-(--row-py) text-body outline-none select-none data-disabled:opacity-55 data-highlighted:bg-selection";
export const listClass = "max-h-(--available-height) min-w-(--anchor-width) overflow-y-auto p-xs";
