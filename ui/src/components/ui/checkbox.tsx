import { Checkbox as BaseCheckbox } from "@base-ui/react/checkbox";
import { Check } from "lucide-react";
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
        <Check aria-hidden className="size-3" strokeWidth={3} />
      </BaseCheckbox.Indicator>
    </BaseCheckbox.Root>
  );
}
