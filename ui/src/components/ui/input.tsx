import { Input as BaseInput } from "@base-ui/react/input";
import type { ComponentProps } from "react";
import { cn, type Styled } from "@/lib/utils";

export const fieldClass =
  "w-full rounded-sm border border-rule-strong bg-surface px-[9px] text-body text-ink placeholder:text-muted disabled:opacity-55 aria-invalid:border-danger data-invalid:border-danger";

export function Input({ className, ...props }: Styled<ComponentProps<typeof BaseInput>>) {
  return <BaseInput className={cn(fieldClass, "h-(--control-h)", className)} {...props} />;
}
