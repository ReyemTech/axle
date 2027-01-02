import { Menu } from "@base-ui/react/menu";
import { Fragment, type ReactElement } from "react";
import { cn } from "@/lib/utils";
import { itemClass, listClass, popupClass } from "./surface";

export interface MenuAction {
  label: string;
  /** What choosing it does; an item with `href` is a link instead. */
  onSelect?: () => void;
  href?: string;
  /** The page it links to is the one shown (`aria-current`). */
  current?: boolean;
  disabled?: boolean;
  danger?: boolean;
  /** A divider above it (Cancel, last in More actions). */
  separator?: boolean;
}

export interface MenuGroup {
  /** The group's heading, in words. */
  label: string;
  actions: MenuAction[];
}

function Item({ a }: { a: MenuAction }) {
  const className = cn(itemClass, a.danger && "text-danger", a.current && "font-semibold");
  if (a.href !== undefined)
    return (
      <Menu.LinkItem
        href={a.href}
        className={className}
        {...(a.current ? { "aria-current": "page" as const } : {})}
      >
        {a.label}
      </Menu.LinkItem>
    );
  return (
    <Menu.Item disabled={a.disabled ?? false} onClick={a.onSelect} className={className}>
      {a.label}
    </Menu.Item>
  );
}

/** A menu of labelled actions or links, optionally in headed groups, opened from a Button. */
export function DropdownMenu({
  trigger,
  actions = [],
  groups = [],
  align = "start",
}: {
  trigger: ReactElement;
  actions?: MenuAction[];
  groups?: MenuGroup[];
  align?: "start" | "end";
}) {
  return (
    <Menu.Root>
      <Menu.Trigger render={trigger} />
      <Menu.Portal>
        <Menu.Positioner sideOffset={4} align={align} className="z-50">
          <Menu.Popup className={cn(popupClass, listClass)}>
            {groups.map((g) => (
              <Menu.Group key={g.label} className="pb-xs">
                <Menu.GroupLabel className="px-sm py-xs text-label text-muted uppercase">
                  {g.label}
                </Menu.GroupLabel>
                {g.actions.map((a) => (
                  <Item key={a.label} a={a} />
                ))}
              </Menu.Group>
            ))}
            {actions.map((a) => (
              <Fragment key={a.label}>
                {a.separator ? <Menu.Separator className="my-xs h-px bg-rule" /> : null}
                <Item a={a} />
              </Fragment>
            ))}
          </Menu.Popup>
        </Menu.Positioner>
      </Menu.Portal>
    </Menu.Root>
  );
}
