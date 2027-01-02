import { Checkbox as BaseCheckbox } from "@base-ui/react/checkbox";
import type { ComponentProps } from "react";
import { cn, type Styled } from "@/lib/utils";

/** A checkbox; give it a visible `<label>` around it or `aria-label`. */
export function Checkbox({
  className,
  ...props
}: Styled<ComponentProps<typeof BaseCheckbox.Root>>) {
  return (
    <BaseCheckbox.Root
      className={cn(
        "inline-flex size-4 shrink-0 items-center justify-center rounded-sm border border-rule-strong bg-surface text-ground data-checked:border-ink data-checked:bg-ink data-disabled:opacity-55",
        className
      )}
      {...props}
    >
      <BaseCheckbox.Indicator>
        {/* The control's own tick, drawn in CSS: a lucide icon only ever sits beside a word. */}
        <span
          aria-hidden
          className="-mt-0.5 block h-2 w-1 rotate-45 border-r-2 border-b-2 border-current"
        />
      </BaseCheckbox.Indicator>
    </BaseCheckbox.Root>
  );
}
