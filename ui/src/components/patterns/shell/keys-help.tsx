import { Dialog } from "@/components/ui/dialog";
import { NAV } from "./nav";

const kbd = "rounded-sm border border-rule-strong bg-surface px-xs font-mono text-meta";

/** `?`: the shell's keyboard shortcuts. */
export function KeysHelp({
  open,
  onOpenChange,
  mod,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** `⌘` on a Mac, `Ctrl` elsewhere. */
  mod: string;
}) {
  const row = "flex items-baseline gap-sm text-body";
  return (
    <Dialog
      open={open}
      onOpenChange={onOpenChange}
      title="Keyboard shortcuts"
      description="Shortcuts wait while you type in a field."
    >
      <h3 className="text-label text-muted uppercase">Go to a page: g then a key</h3>
      <ul className="grid grid-cols-1 gap-xs sm:grid-cols-2">
        {NAV.filter((l) => l.key).map((l) => (
          <li key={l.href} className={row}>
            <kbd className={kbd}>g</kbd> <kbd className={kbd}>{l.key}</kbd> {l.label}
          </li>
        ))}
      </ul>
      <h3 className="text-label text-muted uppercase">Everywhere</h3>
      <ul className="flex flex-col gap-xs">
        <li className={row}>
          <kbd className={kbd}>{mod} K</kbd> Search or jump
        </li>
        <li className={row}>
          <kbd className={kbd}>?</kbd> This list
        </li>
        <li className={row}>
          <kbd className={kbd}>Esc</kbd> Close a dialog or menu
        </li>
      </ul>
    </Dialog>
  );
}
