import { Menu } from "@base-ui/react/menu";
import type { ReactElement } from "react";
import { cn } from "@/lib/utils";
import { itemClass, listClass, popupClass } from "./surface";

export interface MenuAction {
  label: string;
  onSelect: () => void;
  disabled?: boolean;
  danger?: boolean;
}

/** A menu of labelled actions opened from a trigger (a Button). */
export function DropdownMenu({
  trigger,
  actions,
}: {
  trigger: ReactElement;
  actions: MenuAction[];
}) {
  return (
    <Menu.Root>
      <Menu.Trigger render={trigger} />
      <Menu.Portal>
        <Menu.Positioner sideOffset={4} align="start" className="z-50">
          <Menu.Popup className={cn(popupClass, listClass)}>
            {actions.map((a) => (
              <Menu.Item
                key={a.label}
                disabled={a.disabled ?? false}
                onClick={a.onSelect}
                className={cn(itemClass, a.danger && "text-danger")}
              >
                {a.label}
              </Menu.Item>
            ))}
          </Menu.Popup>
        </Menu.Positioner>
      </Menu.Portal>
    </Menu.Root>
  );
}
