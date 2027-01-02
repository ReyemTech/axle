import { useId, useState, type ReactNode } from "react";
import { RadioGroup, RadioItem } from "@/components/ui/radio-group";
import { Textarea } from "@/components/ui/textarea";
import { ActionDialog } from "./action-dialog";
import { FormField } from "./form-field";

export interface ActionSheetInput {
  choice?: string | undefined;
  note?: string | undefined;
}

export interface ActionSheetProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  /** What the decision is about, shown above the input. */
  children?: ReactNode;
  /** Choices as a radio group; `choicesLabel` names the group. */
  choices?: string[];
  choicesLabel?: string;
  choiceRequired?: boolean;
  /** The text box's label; absent: no text box. */
  note?: string | undefined;
  noteRequired?: boolean;
  /** A choice or some text, either, is needed (a reply with quick replies). */
  requireAny?: boolean;
  /** The send button's words: the action itself ("Approve plan"). */
  submitLabel: string;
  pending?: boolean;
  onSubmit: (input: ActionSheetInput) => void;
}

/**
 * A decision that needs reading or input, on `ActionDialog` (a bottom sheet under 640px):
 * what it is about, choices as a radio group and a text box, each optional or required. The
 * send button stays disabled, with the reason in words, until the required input is there.
 */
export function ActionSheet({
  open,
  onOpenChange,
  title,
  children,
  choices = [],
  choicesLabel = "Choose one",
  choiceRequired = false,
  note,
  noteRequired = false,
  requireAny = false,
  submitLabel,
  pending = false,
  onSubmit,
}: ActionSheetProps) {
  const [choice, setChoice] = useState<string | undefined>();
  const [text, setText] = useState("");
  const groupId = useId();
  const missing =
    choiceRequired && !choice
      ? "Choose one to send."
      : noteRequired && text.trim() === ""
        ? `Fill in “${note ?? "the text"}” to send.`
        : requireAny && !choice && text.trim() === ""
          ? "Choose one or write a note to send."
          : null;
  return (
    <ActionDialog
      open={open}
      onOpenChange={onOpenChange}
      title={title}
      submitLabel={submitLabel}
      onSubmit={() => onSubmit({ choice, note: text })}
      disabled={missing !== null}
      pending={pending}
    >
      {children ? (
        <div className="flex max-h-[40dvh] flex-col gap-sm overflow-y-auto">{children}</div>
      ) : null}
      {choices.length > 0 ? (
        <div className="flex flex-col gap-xs">
          <p id={groupId} className="text-meta font-semibold text-muted">
            {choicesLabel}
          </p>
          <RadioGroup
            aria-labelledby={groupId}
            {...(choice === undefined ? {} : { value: choice })}
            onValueChange={(v) => setChoice(String(v))}
          >
            {choices.map((c) => (
              <RadioItem key={c} value={c}>
                {c}
              </RadioItem>
            ))}
          </RadioGroup>
        </div>
      ) : null}
      {note ? (
        <FormField label={note}>
          <Textarea rows={3} value={text} onChange={(e) => setText(e.target.value)} />
        </FormField>
      ) : null}
      {missing ? <p className="text-meta text-muted">{missing}</p> : null}
    </ActionDialog>
  );
}
