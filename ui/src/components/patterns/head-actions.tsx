import { Button } from "@/components/ui/button";
import { DropdownMenu, type MenuAction } from "@/components/ui/dropdown-menu";

export interface HeadAction {
  /** The verb, in words. */
  label: string;
  onSelect: () => void;
  /** The most likely next step: the one primary button, kept on a phone. */
  primary?: boolean;
  disabled?: boolean;
  /** A rarer action: in **More actions** at every width. */
  more?: boolean;
  /** Danger text (Cancel task…). */
  danger?: boolean;
  /** A divider above it in the menu (Cancel, last below a divider). */
  separator?: boolean;
}

const item = (a: HeadAction): MenuAction => ({
  label: a.label,
  onSelect: a.onSelect,
  disabled: a.disabled ?? false,
  danger: a.danger ?? false,
  separator: a.separator ?? false,
});

/**
 * A PageHead's actions (The State-Driven Actions Rule): only the ones valid now, the most
 * likely one primary, rarer ones (`more`) in a **More actions** menu. Under 640px of
 * container (a phone) they collapse to the primary action plus **More actions** holding the
 * rest.
 */
export function HeadActions({ actions }: { actions: HeadAction[] }) {
  const primary = actions.find((a) => a.primary);
  const visible = actions.filter((a) => !a.more);
  const rare = actions.filter((a) => a.more);
  const others = actions.filter((a) => a !== primary);
  const button = (a: HeadAction) => (
    <Button
      key={a.label}
      variant={a.primary ? "primary" : a.danger ? "danger" : "secondary"}
      disabled={a.disabled ?? false}
      onClick={a.onSelect}
    >
      {a.label}
    </Button>
  );
  const menu = (list: HeadAction[]) =>
    list.length > 0 ? (
      <DropdownMenu align="end" trigger={<Button>More actions</Button>} actions={list.map(item)} />
    ) : null;
  return (
    <>
      <div className="hidden flex-wrap gap-sm @min-[40rem]:flex">
        {visible.map(button)}
        {menu(rare)}
      </div>
      <div className="flex gap-sm @min-[40rem]:hidden">
        {primary ? button(primary) : null}
        {menu(others)}
      </div>
    </>
  );
}
