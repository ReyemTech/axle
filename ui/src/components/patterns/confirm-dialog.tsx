import type { ReactElement, ReactNode } from "react";
import { AlertDialog, AlertDialogClose } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";

export interface ConfirmDialogProps {
  trigger: ReactElement;
  title: string;
  description: ReactNode;
  /** The confirm button's words: the action itself ("Cancel task"), never "OK". */
  confirmLabel: string;
  onConfirm: () => void;
  /** A destructive action gets the danger button. */
  danger?: boolean;
}

/** Asks before an action that cannot be undone. Replaces window.confirm. */
export function ConfirmDialog({
  trigger,
  title,
  description,
  confirmLabel,
  onConfirm,
  danger = false,
}: ConfirmDialogProps) {
  return (
    <AlertDialog
      trigger={trigger}
      title={title}
      description={description}
      actions={
        <>
          <AlertDialogClose render={<Button>Keep it</Button>} />
          <AlertDialogClose
            render={
              <Button variant={danger ? "danger" : "primary"} onClick={onConfirm}>
                {confirmLabel}
              </Button>
            }
          />
        </>
      }
    />
  );
}
