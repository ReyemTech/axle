import { Combobox as BaseCombobox } from "@base-ui/react/combobox";
import { Dialog as BaseDialog } from "@base-ui/react/dialog";
import { useId, useRef } from "react";
import { cn } from "@/lib/utils";
import { Button } from "./button";
import type { OptionGroup } from "./combobox";
import { OptionLabel } from "./combobox";
import { fieldClass } from "./input";
import type { Option } from "./select";
import { backdropClass, itemClass, popupClass } from "./surface";

export interface CommandDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** The dialog's heading ("Search or jump"). */
  title: string;
  /** The search field's accessible name. */
  label: string;
  placeholder?: string;
  /** What to show, already filtered for `query` (the caller decides what matches). */
  groups: OptionGroup[];
  query: string;
  onQueryChange: (query: string) => void;
  onSelect: (option: Option) => void;
  /** Shown when no group has an item. */
  empty: string;
  /** A line under the field: how to use it, or that a search is running. */
  help?: string;
}

/**
 * A search field over a list of choices in a dialog: the command palette and the full-screen
 * pickers. Arrow keys move, `Enter` picks (from the field, the first), `Esc` closes and
 * returns focus. Under 640px it fills the screen, its field at the top, so the on-screen
 * keyboard never covers the field or the first results.
 */
export function CommandDialog({
  open,
  onOpenChange,
  title,
  label,
  placeholder,
  groups,
  query,
  onQueryChange,
  onSelect,
  empty,
  help,
}: CommandDialogProps) {
  const helpId = useId();
  const field = useRef<HTMLInputElement | null>(null);
  const nothing = groups.every((g) => g.items.length === 0);
  return (
    <BaseDialog.Root open={open} onOpenChange={(o: boolean) => onOpenChange(o)}>
      <BaseDialog.Portal>
        <BaseDialog.Backdrop className={backdropClass} />
        <BaseDialog.Popup
          initialFocus={field}
          className={cn(
            popupClass,
            "fixed z-50 flex flex-col gap-sm p-md",
            "sm:top-[12vh] sm:left-1/2 sm:max-h-[70vh] sm:w-[min(36rem,calc(100vw-2rem))] sm:-translate-x-1/2",
            "max-sm:inset-0 max-sm:h-dvh max-sm:rounded-none max-sm:border-0 max-sm:pt-[max(var(--spacing-md),env(safe-area-inset-top))]"
          )}
        >
          <div className="flex items-center justify-between gap-md">
            <BaseDialog.Title className="font-display text-headline">{title}</BaseDialog.Title>
            <BaseDialog.Close render={<Button size="sm">Close</Button>} />
          </div>
          <BaseCombobox.Root
            inline
            open={open}
            onOpenChange={(o: boolean) => {
              if (!o) onOpenChange(false);
            }}
            items={groups}
            filter={null}
            value={null}
            inputValue={query}
            onInputValueChange={(v: string) => onQueryChange(v)}
            onValueChange={(v: Option | null) => {
              if (v) onSelect(v);
            }}
            isItemEqualToValue={(a: Option, b: Option) => a.value === b.value}
            autoHighlight
          >
            <BaseCombobox.Input
              ref={field}
              aria-label={label}
              aria-describedby={help ? helpId : undefined}
              placeholder={placeholder}
              enterKeyHint="go"
              autoComplete="off"
              spellCheck={false}
              className={cn(fieldClass, "h-(--control-h)")}
            />
            {help ? (
              <p id={helpId} className="text-meta text-muted" aria-live="polite">
                {help}
              </p>
            ) : null}
            {nothing ? <p className="px-sm py-xs text-body text-muted">{empty}</p> : null}
            <BaseCombobox.List className="min-h-0 flex-1 overflow-y-auto empty:hidden">
              {(group: OptionGroup) =>
                group.items.length === 0 ? null : (
                  <BaseCombobox.Group
                    key={group.label}
                    items={group.items}
                    className="pb-xs last:pb-0"
                  >
                    <BaseCombobox.GroupLabel className="px-sm py-xs text-label text-muted uppercase">
                      {group.label}
                    </BaseCombobox.GroupLabel>
                    <BaseCombobox.Collection>
                      {(item: Option) => (
                        <BaseCombobox.Item key={item.value} value={item} className={itemClass}>
                          <OptionLabel option={item} />
                        </BaseCombobox.Item>
                      )}
                    </BaseCombobox.Collection>
                  </BaseCombobox.Group>
                )
              }
            </BaseCombobox.List>
          </BaseCombobox.Root>
        </BaseDialog.Popup>
      </BaseDialog.Portal>
    </BaseDialog.Root>
  );
}
