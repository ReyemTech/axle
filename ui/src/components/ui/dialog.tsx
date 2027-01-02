import { Dialog as BaseDialog } from "@base-ui/react/dialog";
import type { ReactElement, ReactNode } from "react";
import { cn } from "@/lib/utils";
import { Button } from "./button";
import { backdropClass, popupClass } from "./surface";

/** Below `sm` (640px) every Dialog and Sheet is a bottom sheet. */
const bottomSheet =
  "max-sm:inset-x-0 max-sm:bottom-0 max-sm:max-h-[85dvh] max-sm:w-full max-sm:rounded-b-none max-sm:border-b-0 max-sm:pb-[max(var(--spacing-lg),env(safe-area-inset-bottom))]";

export interface DialogProps {
  /** The element that opens it, usually a Button. */
  trigger?: ReactElement;
  title: string;
  description?: string;
  children?: ReactNode;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  /**
   * `sheet` slides in from the right edge (the Sheet primitive). Under 640px of viewport
   * both become a bottom sheet: full width, from the bottom edge, scrolling inside.
   */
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
            "fixed z-50 flex flex-col gap-md overflow-y-auto p-lg",
            side === "center"
              ? "sm:top-1/2 sm:left-1/2 sm:w-[min(32rem,calc(100vw-2rem))] sm:-translate-x-1/2 sm:-translate-y-1/2"
              : "sm:top-0 sm:right-0 sm:h-full sm:w-[min(28rem,100vw)] sm:rounded-none sm:border-y-0 sm:border-r-0",
            bottomSheet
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
