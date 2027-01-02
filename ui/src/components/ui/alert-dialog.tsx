import { AlertDialog as BaseAlertDialog } from "@base-ui/react/alert-dialog";
import type { ReactElement, ReactNode } from "react";
import { cn } from "@/lib/utils";
import { backdropClass, popupClass } from "./surface";

export interface AlertDialogProps {
  trigger?: ReactElement;
  title: string;
  description: ReactNode;
  /** More than a sentence (a list), under the description. */
  body?: ReactNode;
  /** The buttons; wrap each that closes it in AlertDialogClose. */
  actions: ReactNode;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
}

/** A dialog that interrupts to confirm a decision; it does not close on an outside click. */
export function AlertDialog({
  trigger,
  title,
  description,
  body,
  actions,
  open,
  onOpenChange,
}: AlertDialogProps) {
  return (
    <BaseAlertDialog.Root
      {...(open === undefined ? {} : { open })}
      {...(onOpenChange ? { onOpenChange: (o: boolean) => onOpenChange(o) } : {})}
    >
      {trigger ? <BaseAlertDialog.Trigger render={trigger} /> : null}
      <BaseAlertDialog.Portal>
        <BaseAlertDialog.Backdrop className={backdropClass} />
        <BaseAlertDialog.Popup
          className={cn(
            popupClass,
            "fixed top-1/2 left-1/2 z-50 flex w-[min(28rem,calc(100vw-2rem))] -translate-x-1/2 -translate-y-1/2 flex-col gap-md p-lg"
          )}
        >
          <BaseAlertDialog.Title className="font-display text-headline">
            {title}
          </BaseAlertDialog.Title>
          <BaseAlertDialog.Description className="text-body text-muted">
            {description}
          </BaseAlertDialog.Description>
          {body ? <div className="max-h-[50vh] overflow-y-auto">{body}</div> : null}
          <div className="flex justify-end gap-sm">{actions}</div>
        </BaseAlertDialog.Popup>
      </BaseAlertDialog.Portal>
    </BaseAlertDialog.Root>
  );
}

export function AlertDialogClose({ render }: { render: ReactElement }) {
  return <BaseAlertDialog.Close render={render} />;
}
