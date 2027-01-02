import type { ReactElement, ReactNode } from "react";
import { AlertDialog, AlertDialogClose } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";

export interface ConfirmDialogProps {
  /** The element that opens it; without one, `open` and `onOpenChange` control it. */
  trigger?: ReactElement;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  title: string;
  description: ReactNode;
  /** What it will act on, in more than a sentence (a list), under the description. */
  body?: ReactNode;
  /** The confirm button is disabled (nothing to act on, or still reading). */
  confirmDisabled?: boolean;
  /** The confirm button's words: the action itself ("Cancel task"), never "OK". */
  confirmLabel: string;
  onConfirm: () => void;
  /** A destructive action gets the danger button. */
  danger?: boolean;
}

/** Asks before an action that cannot be undone. Replaces window.confirm. */
export function ConfirmDialog({
  trigger,
  open,
  onOpenChange,
  title,
  description,
  body,
  confirmDisabled = false,
  confirmLabel,
  onConfirm,
  danger = false,
}: ConfirmDialogProps) {
  return (
    <AlertDialog
      {...(trigger ? { trigger } : {})}
      {...(open === undefined ? {} : { open })}
      {...(onOpenChange ? { onOpenChange } : {})}
      title={title}
      description={description}
      body={body}
      actions={
        <>
          <AlertDialogClose render={<Button>Keep it</Button>} />
          <AlertDialogClose
            render={
              <Button
                variant={danger ? "danger" : "primary"}
                disabled={confirmDisabled}
                onClick={onConfirm}
              >
                {confirmLabel}
              </Button>
            }
          />
        </>
      }
    />
  );
}
