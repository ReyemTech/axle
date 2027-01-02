import { HeadActions, type HeadAction } from "./head-actions";

/**
 * A phone's actions on the rows ticked in a list: a bar stuck to the bottom of the screen
 * (under the thumb) saying how many are selected, with the same actions the PageHead holds
 * on a wide screen (the primary plus **More actions**). Shown only while something is
 * selected, and only under 640px of container: wider, the PageHead holds them.
 */
export function SelectionBar({ count, actions }: { count: number; actions: HeadAction[] }) {
  if (count === 0) return null;
  return (
    <div
      role="region"
      aria-label="Selected tasks"
      className="sticky bottom-0 z-10 -mx-md flex items-center justify-between gap-sm border-t border-rule-strong bg-surface px-md py-sm @min-[40rem]:hidden"
    >
      <p className="text-body font-semibold" role="status">
        {count} selected
      </p>
      <div className="flex gap-sm">
        <HeadActions actions={actions} />
      </div>
    </div>
  );
}
