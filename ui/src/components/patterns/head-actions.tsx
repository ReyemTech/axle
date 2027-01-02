import { Button } from "@/components/ui/button";
import { DropdownMenu } from "@/components/ui/dropdown-menu";

export interface HeadAction {
  /** The verb, in words. */
  label: string;
  onSelect: () => void;
  /** The most likely next step: the one primary button, kept on a phone. */
  primary?: boolean;
  disabled?: boolean;
}

/**
 * A PageHead's actions (The State-Driven Actions Rule): only the ones valid now, the most
 * likely one primary. Under 640px of container (a phone) they collapse to the primary
 * action plus a **More actions** menu holding the rest.
 */
export function HeadActions({ actions }: { actions: HeadAction[] }) {
  const primary = actions.find((a) => a.primary);
  const others = actions.filter((a) => a !== primary);
  const button = (a: HeadAction) => (
    <Button
      key={a.label}
      variant={a.primary ? "primary" : "secondary"}
      disabled={a.disabled ?? false}
      onClick={a.onSelect}
    >
      {a.label}
    </Button>
  );
  return (
    <>
      <div className="hidden flex-wrap gap-sm @min-[40rem]:flex">{actions.map(button)}</div>
      <div className="flex gap-sm @min-[40rem]:hidden">
        {primary ? button(primary) : null}
        {others.length > 0 ? (
          <DropdownMenu
            trigger={<Button>More actions</Button>}
            actions={others.map((a) => ({
              label: a.label,
              onSelect: a.onSelect,
              disabled: a.disabled ?? false,
            }))}
          />
        ) : null}
      </div>
    </>
  );
}
