import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { RadioGroup, RadioItem } from "@/components/ui/radio-group";
import { Textarea } from "@/components/ui/textarea";
import { FormField } from "./form-field";

interface TextProps {
  label: string;
  value: string;
  onChange: (value: string) => void;
  hint?: string;
  error?: string | null;
  required?: boolean;
  placeholder?: string;
}

function Text({
  label,
  value,
  onChange,
  hint,
  error,
  required,
  placeholder,
  multiline,
}: TextProps & { multiline: boolean }) {
  const props = {
    value,
    required: required ?? false,
    ...(placeholder ? { placeholder } : {}),
    onChange: (e: { currentTarget: { value: string } }) => onChange(e.currentTarget.value),
  };
  return (
    <FormField label={label} {...(hint ? { hint } : {})} error={error}>
      {multiline ? <Textarea rows={4} {...props} /> : <Input {...props} />}
    </FormField>
  );
}

/** A labelled one-line text field. */
export function TextField(props: TextProps) {
  return <Text {...props} multiline={false} />;
}

/** A labelled multi-line text field (a note, a reply). */
export function TextAreaField(props: TextProps) {
  return <Text {...props} multiline />;
}

/** One of a few choices, each in words (a RadioGroup with its legend). */
export function ChoiceField({
  label,
  options,
  value,
  onChange,
}: {
  label: string;
  options: { value: string; label: string; disabled?: boolean }[];
  value: string;
  onChange: (value: string) => void;
}) {
  return (
    <fieldset className="flex flex-col gap-xs">
      <legend className="pb-xs text-meta font-semibold text-muted">{label}</legend>
      <RadioGroup value={value} onValueChange={(v) => onChange(String(v))} aria-label={label}>
        {options.map((o) => (
          <RadioItem key={o.value} value={o.value} {...(o.disabled ? { disabled: true } : {})}>
            {o.label}
          </RadioItem>
        ))}
      </RadioGroup>
    </fieldset>
  );
}

/** A labelled yes-or-no (the high-risk approval a merge needs). */
export function CheckField({
  label,
  checked,
  onChange,
}: {
  label: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
}) {
  return (
    <label className="inline-flex items-center gap-sm text-body">
      <Checkbox checked={checked} onCheckedChange={(c) => onChange(c)} />
      {label}
    </label>
  );
}
