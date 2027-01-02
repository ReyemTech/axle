import type { ReactNode } from "react";
import { Button } from "@/components/ui/button";
import { Dialog } from "@/components/ui/dialog";

export interface ActionDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** The action's verb ("Approve plan"). */
  title: string;
  description?: string;
  children?: ReactNode;
  /** The submit button's words, repeating the verb ("Merge 2 PRs"); none: read-only. */
  submitLabel?: string;
  onSubmit?: () => void;
  /** A second way out of the same form ("Reject"), beside the submit button. */
  secondary?: { label: string; onSelect: () => void; disabled?: boolean };
  /** Submit is not possible yet (a required field is empty). */
  disabled?: boolean;
  /** The write is under way: both buttons wait. */
  pending?: boolean;
  danger?: boolean;
  /** `sheet` for large content (a plan, a merge stack). */
  side?: "center" | "sheet";
}

/**
 * An action that needs input (The State-Driven Actions Rule): a Dialog titled with the
 * verb, its fields, and a submit button that repeats it. Enter in a field submits; Esc and
 * the labelled Close dismiss it. Under 640px of viewport it is a bottom sheet.
 */
export function ActionDialog({
  open,
  onOpenChange,
  title,
  description,
  children,
  submitLabel,
  onSubmit,
  secondary,
  disabled = false,
  pending = false,
  danger = false,
  side = "center",
}: ActionDialogProps) {
  return (
    <Dialog
      open={open}
      onOpenChange={onOpenChange}
      title={title}
      side={side}
      {...(description ? { description } : {})}
    >
      <form
        className="flex flex-col gap-md"
        onSubmit={(e) => {
          e.preventDefault();
          if (!disabled && !pending) onSubmit?.();
        }}
      >
        {children}
        {submitLabel || secondary ? (
          <div className="flex flex-wrap justify-end gap-sm">
            {secondary ? (
              <Button
                disabled={pending || (secondary.disabled ?? false)}
                onClick={secondary.onSelect}
              >
                {secondary.label}
              </Button>
            ) : null}
            {submitLabel ? (
              <Button
                type="submit"
                variant={danger ? "danger" : "primary"}
                disabled={disabled || pending}
              >
                {pending ? "Working…" : submitLabel}
              </Button>
            ) : null}
          </div>
        ) : null}
      </form>
    </Dialog>
  );
}
