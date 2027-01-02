import { Switch as BaseSwitch } from "@base-ui/react/switch";
import type { ComponentProps } from "react";
import { cn, type Styled } from "@/lib/utils";

export function Switch({ className, ...props }: Styled<ComponentProps<typeof BaseSwitch.Root>>) {
  return (
    <BaseSwitch.Root
      className={cn(
        "relative inline-flex h-4.5 w-8 shrink-0 items-center rounded-full border border-rule-strong bg-surface-2 px-px data-checked:border-ok data-checked:bg-ok data-disabled:opacity-55",
        className
      )}
      {...props}
    >
      <BaseSwitch.Thumb className="size-3.5 rounded-full bg-card transition-transform data-checked:translate-x-3.5" />
    </BaseSwitch.Root>
  );
}
