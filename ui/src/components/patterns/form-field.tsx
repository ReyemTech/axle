import { useId, type ReactElement, cloneElement } from "react";

export interface FormFieldProps {
  label: string;
  /** The control: an Input or Textarea. It gets the id, aria-invalid and aria-describedby. */
  children: ReactElement<{ id?: string; "aria-invalid"?: boolean; "aria-describedby"?: string }>;
  hint?: string;
  /** Shown under the control, in words, as soon as it is set. */
  error?: string | null | undefined;
}

/** A labelled control with its hint and inline error. */
export function FormField({ label, children, hint, error }: FormFieldProps) {
  const id = useId();
  const described = [hint ? `${id}-hint` : "", error ? `${id}-error` : ""]
    .filter(Boolean)
    .join(" ");
  return (
    <div className="flex flex-col gap-xs">
      <label htmlFor={id} className="text-meta font-semibold text-muted">
        {label}
      </label>
      {cloneElement(children, {
        id,
        ...(error ? { "aria-invalid": true } : {}),
        ...(described ? { "aria-describedby": described } : {}),
      })}
      {hint ? (
        <p id={`${id}-hint`} className="text-meta text-muted">
          {hint}
        </p>
      ) : null}
      {error ? (
        <p id={`${id}-error`} className="text-meta font-semibold text-danger">
          Error: {error}
        </p>
      ) : null}
    </div>
  );
}
