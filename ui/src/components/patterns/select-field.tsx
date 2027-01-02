import { Select, type Option } from "@/components/ui/select";

export type { Option };

/** A labelled choice of a few fixed options (a page's filter): the Select primitive. */
export function SelectField(props: {
  label: string;
  options: Option[];
  value: string;
  onValueChange: (value: string) => void;
}) {
  const { onValueChange, ...rest } = props;
  return (
    <div className="flex flex-col gap-xs">
      <Select
        {...rest}
        onValueChange={(v) => {
          if (v !== null) onValueChange(v);
        }}
      />
    </div>
  );
}
