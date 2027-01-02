import { Collapsible as BaseCollapsible } from "@base-ui/react/collapsible";
import { ChevronRight } from "lucide-react";
import type { ReactNode } from "react";

/** A labelled section that opens and closes; the label says what it holds. */
export function Collapsible({
  label,
  children,
  defaultOpen = false,
}: {
  label: string;
  children: ReactNode;
  defaultOpen?: boolean;
}) {
  return (
    <BaseCollapsible.Root defaultOpen={defaultOpen}>
      <BaseCollapsible.Trigger className="group inline-flex cursor-pointer items-center gap-xs text-title text-ink">
        <ChevronRight
          aria-hidden
          className="size-4 transition-transform group-data-panel-open:rotate-90"
        />
        {label}
      </BaseCollapsible.Trigger>
      <BaseCollapsible.Panel className="pt-sm pl-lg">{children}</BaseCollapsible.Panel>
    </BaseCollapsible.Root>
  );
}
