import { Dialog as BaseDialog } from "@base-ui/react/dialog";
import type { ReactElement, ReactNode } from "react";
import { cn } from "@/lib/utils";
import { Button } from "./button";
import { backdropClass, popupClass } from "./surface";

export interface DialogProps {
  /** The element that opens it, usually a Button. */
  trigger?: ReactElement;
  title: string;
  description?: string;
  children?: ReactNode;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  /** `sheet` slides in from the right edge (the Sheet primitive). */
  side?: "center" | "sheet";
}

export function Dialog({
  trigger,
  title,
  description,
  children,
  open,
  onOpenChange,
  side = "center",
}: DialogProps) {
  return (
    <BaseDialog.Root
      {...(open === undefined ? {} : { open })}
      {...(onOpenChange ? { onOpenChange: (o: boolean) => onOpenChange(o) } : {})}
    >
      {trigger ? <BaseDialog.Trigger render={trigger} /> : null}
      <BaseDialog.Portal>
        <BaseDialog.Backdrop className={backdropClass} />
        <BaseDialog.Popup
          className={cn(
            popupClass,
            "fixed z-50 flex flex-col gap-md p-lg",
            side === "center"
              ? "top-1/2 left-1/2 w-[min(32rem,calc(100vw-2rem))] -translate-x-1/2 -translate-y-1/2"
              : "top-0 right-0 h-full w-[min(28rem,100vw)] rounded-none border-y-0 border-r-0"
          )}
        >
          <div className="flex items-start justify-between gap-md">
            <BaseDialog.Title className="font-display text-headline">{title}</BaseDialog.Title>
            {/* A labelled Close, never a bare X (DESIGN.md, Iconography). */}
            <BaseDialog.Close render={<Button size="sm">Close</Button>} />
          </div>
          {description ? (
            <BaseDialog.Description className="text-body text-muted">
              {description}
            </BaseDialog.Description>
          ) : null}
          {children}
        </BaseDialog.Popup>
      </BaseDialog.Portal>
    </BaseDialog.Root>
  );
}

/** Closes the surrounding Dialog or Sheet; render a Button through it. */
export function DialogClose({ render }: { render: ReactElement }) {
  return <BaseDialog.Close render={render} />;
}

/** A Dialog that slides in from the right edge. */
export function Sheet(props: Omit<DialogProps, "side">) {
  return <Dialog {...props} side="sheet" />;
}
