import { Tooltip as BaseTooltip } from "@base-ui/react/tooltip";
import { useState, type ReactElement, type ReactNode } from "react";
import { cn } from "@/lib/utils";
import { popupClass } from "./surface";

export const TooltipProvider = BaseTooltip.Provider;

/**
 * Extra words on hover, focus or a tap (a touch screen has no hover: nothing is hover-only).
 * The trigger still needs its own label, and nothing a user must know lives only here.
 */
export function Tooltip({ content, children }: { content: ReactNode; children: ReactElement }) {
  const [open, setOpen] = useState(false);
  return (
    <BaseTooltip.Root open={open} onOpenChange={setOpen}>
      <BaseTooltip.Trigger
        render={children}
        onClick={() => {
          setOpen((o) => !o);
        }}
      />
      <BaseTooltip.Portal>
        <BaseTooltip.Positioner sideOffset={6} className="z-50">
          <BaseTooltip.Popup
            className={cn(popupClass, "max-w-80 rounded-sm px-sm py-xs text-meta")}
          >
            {content}
          </BaseTooltip.Popup>
        </BaseTooltip.Positioner>
      </BaseTooltip.Portal>
    </BaseTooltip.Root>
  );
}
