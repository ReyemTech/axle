import { Radio } from "@base-ui/react/radio";
import { RadioGroup as BaseRadioGroup } from "@base-ui/react/radio-group";
import type { ComponentProps } from "react";
import { cn, type Styled } from "@/lib/utils";

export function RadioGroup({ className, ...props }: Styled<ComponentProps<typeof BaseRadioGroup>>) {
  return <BaseRadioGroup className={cn("flex flex-col gap-xs", className)} {...props} />;
}

/** One option of a RadioGroup, with its label in words. */
export function RadioItem({
  value,
  children,
  disabled,
}: {
  value: string;
  children: string;
  disabled?: boolean;
}) {
  return (
    <label className="inline-flex items-center gap-sm text-body">
      <Radio.Root
        value={value}
        disabled={disabled ?? false}
        className="inline-flex size-4 items-center justify-center rounded-full border border-rule-strong bg-surface data-checked:border-ink data-disabled:opacity-55"
      >
        <Radio.Indicator className="size-2 rounded-full bg-ink" />
      </Radio.Root>
      {children}
    </label>
  );
}
