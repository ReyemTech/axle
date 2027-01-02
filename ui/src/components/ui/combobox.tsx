import { Combobox as BaseCombobox } from "@base-ui/react/combobox";
import { Check } from "lucide-react";
import { useId } from "react";
import { matchesQuery } from "@/lib/project";
import { cn } from "@/lib/utils";
import { fieldClass } from "./input";
import type { Option } from "./select";
import { itemClass, listClass, popupClass } from "./surface";

export interface OptionGroup {
  /** The group's heading, in words. */
  label: string;
  items: Option[];
}

export interface ComboboxProps {
  label: string;
  groups: OptionGroup[];
  value: Option | null;
  onValueChange: (value: Option | null) => void;
  placeholder?: string;
  /** Shown when nothing matches the typed text. */
  empty?: string;
  disabled?: boolean;
}

/** Picks one option from a long list by typing to filter it. */
export function Combobox({
  label,
  groups,
  value,
  onValueChange,
  placeholder = "Type to search",
  empty = "Nothing matches.",
  disabled = false,
}: ComboboxProps) {
  const id = useId();
  return (
    <BaseCombobox.Root
      items={groups}
      value={value}
      onValueChange={(v) => onValueChange(v)}
      isItemEqualToValue={(a: Option, b: Option) => a.value === b.value}
      filter={(item: Option, query: string) => matchesQuery(item.search ?? item.label, query)}
      disabled={disabled}
    >
      <div className="flex flex-col gap-xs">
        <label htmlFor={id} className="text-label text-muted uppercase">
          {label}
        </label>
        <BaseCombobox.Input
          id={id}
          placeholder={placeholder}
          className={cn(fieldClass, "h-(--control-h) min-w-56")}
        />
      </div>
      <BaseCombobox.Portal>
        <BaseCombobox.Positioner sideOffset={4} className="z-50">
          <BaseCombobox.Popup className={popupClass}>
            <BaseCombobox.Empty className="px-md py-sm text-body text-muted empty:hidden">
              {empty}
            </BaseCombobox.Empty>
            <BaseCombobox.List className={listClass}>
              {(group: OptionGroup) => (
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
                        <BaseCombobox.ItemIndicator className="w-4">
                          <Check aria-hidden className="size-4" />
                        </BaseCombobox.ItemIndicator>
                        <OptionLabel option={item} />
                      </BaseCombobox.Item>
                    )}
                  </BaseCombobox.Collection>
                </BaseCombobox.Group>
              )}
            </BaseCombobox.List>
          </BaseCombobox.Popup>
        </BaseCombobox.Positioner>
      </BaseCombobox.Portal>
    </BaseCombobox.Root>
  );
}

/** An option's label, its lead muted and the rest bold, then its hint. */
export function OptionLabel({ option: { label, lead, hint } }: { option: Option }) {
  const split = lead !== undefined && label.startsWith(lead);
  return (
    <span className="flex min-w-0 items-baseline gap-sm">
      <span className="truncate">
        {split ? (
          <>
            {/* A trailing space goes outside the span, so it stays in the accessible name. */}
            <span className="text-muted">{lead.trimEnd()}</span>
            {lead.slice(lead.trimEnd().length)}
            <strong className="font-semibold">{label.slice(lead.length)}</strong>
          </>
        ) : (
          label
        )}
      </span>
      {/* The space keeps the label and hint apart in the accessible name. */}
      {hint ? (
        <>
          {" "}
          <span className="truncate text-meta text-muted">{hint}</span>
        </>
      ) : null}
    </span>
  );
}
