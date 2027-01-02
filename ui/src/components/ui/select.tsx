import { Select as BaseSelect } from "@base-ui/react/select";
import { Check, ChevronsUpDown } from "lucide-react";
import { cn } from "@/lib/utils";
import { fieldClass } from "./input";
import { itemClass, listClass, popupClass } from "./surface";

export interface Option {
  value: string;
  /** What the option shows, and what an input shows once it is picked. */
  label: string;
  /** A muted start of the label (an org before its repo); the rest is bold. */
  lead?: string;
  /** Secondary text beside the label in the list. */
  hint?: string | null;
  /** What typing matches, when more than the label (words in any order). */
  search?: string;
}

export interface SelectProps {
  /** The visible label, in words. */
  label: string;
  options: Option[];
  value: string | null;
  onValueChange: (value: string | null) => void;
  placeholder?: string;
  disabled?: boolean;
}

/** Picks one of a few fixed options. For a long or searchable list use Combobox. */
export function Select({
  label,
  options,
  value,
  onValueChange,
  placeholder = "Choose…",
  disabled = false,
}: SelectProps) {
  return (
    <BaseSelect.Root
      items={options}
      value={value}
      onValueChange={(v) => onValueChange(v)}
      disabled={disabled}
    >
      <BaseSelect.Label className="text-label text-muted uppercase">{label}</BaseSelect.Label>
      <BaseSelect.Trigger
        className={cn(
          fieldClass,
          "flex h-(--control-h) min-w-40 cursor-pointer items-center justify-between gap-sm"
        )}
      >
        <BaseSelect.Value className="data-placeholder:text-muted" placeholder={placeholder} />
        <BaseSelect.Icon>
          <ChevronsUpDown aria-hidden className="size-4 text-muted" />
        </BaseSelect.Icon>
      </BaseSelect.Trigger>
      <BaseSelect.Portal>
        {/* alignItemWithTrigger would need an inline <style>; the CSP forbids it. */}
        <BaseSelect.Positioner alignItemWithTrigger={false} sideOffset={4} className="z-50">
          <BaseSelect.Popup className={popupClass}>
            <BaseSelect.List className={listClass}>
              {options.map((o) => (
                <BaseSelect.Item key={o.value} value={o.value} className={itemClass}>
                  <BaseSelect.ItemIndicator className="w-4">
                    <Check aria-hidden className="size-4" />
                  </BaseSelect.ItemIndicator>
                  <BaseSelect.ItemText>{o.label}</BaseSelect.ItemText>
                </BaseSelect.Item>
              ))}
            </BaseSelect.List>
          </BaseSelect.Popup>
        </BaseSelect.Positioner>
      </BaseSelect.Portal>
    </BaseSelect.Root>
  );
}
