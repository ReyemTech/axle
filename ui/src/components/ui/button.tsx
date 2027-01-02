import { Button as BaseButton } from "@base-ui/react/button";
import { cva, type VariantProps } from "class-variance-authority";
import type { ComponentProps } from "react";
import { cn, type Styled } from "@/lib/utils";

export const buttonVariants = cva(
  "inline-flex h-(--control-h) shrink-0 cursor-pointer items-center justify-center gap-xs rounded-md border px-md text-body font-semibold whitespace-nowrap select-none [transition:background-color_var(--motion-fast),border-color_var(--motion-fast)] disabled:cursor-not-allowed disabled:opacity-55 data-disabled:cursor-not-allowed data-disabled:opacity-55",
  {
    variants: {
      variant: {
        primary:
          "border-ink bg-ink text-ground hover:not-data-disabled:bg-muted active:not-data-disabled:translate-y-px motion-reduce:active:translate-y-0",
        secondary: "border-card-border bg-card text-ink hover:not-data-disabled:bg-surface-2",
        danger:
          "border-danger-border bg-danger-soft text-danger hover:not-data-disabled:border-danger",
        ghost: "border-transparent bg-transparent text-ink hover:not-data-disabled:bg-surface-2",
      },
      size: { default: "", sm: "h-6 px-sm text-meta pointer-coarse:h-11" },
    },
    defaultVariants: { variant: "secondary", size: "default" },
  }
);

export type ButtonProps = Styled<ComponentProps<typeof BaseButton>> &
  VariantProps<typeof buttonVariants>;

/** Every button in the app. A label in words is required; an icon never stands alone. */
export function Button({ className, variant, size, type = "button", ...props }: ButtonProps) {
  return (
    <BaseButton
      type={type}
      className={cn(buttonVariants({ variant, size }), className)}
      {...props}
    />
  );
}
