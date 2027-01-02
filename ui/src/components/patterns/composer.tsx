import { useId, useState, type SyntheticEvent, type KeyboardEvent } from "react";
import { Button } from "@/components/ui/button";
import { Textarea } from "@/components/ui/textarea";
import { loadDraft, saveDraft } from "@/lib/drafts";
import { cn } from "@/lib/utils";
import { modKey } from "./shell/shell";

export interface ComposerProps {
  /** What the box is for, in words ("Message acme › api · mac · claude-code"). */
  label: string;
  /** Where the unsent draft is kept (one per conversation or thread, e.g. `chat:<agent>`). */
  draftKey: string;
  /** Sends the text; a rejection keeps it and shows the error's words. */
  onSend: (text: string) => Promise<unknown>;
  /** The submit button's verb. */
  verb?: string;
  /** A line under the box, beside the shortcut. */
  hint?: string;
  className?: string;
}

/**
 * The one inline input (The State-Driven Actions Rule): a growing multi-line box and its
 * Send button. `Ctrl`/`⌘` + `Enter` sends, `Enter` adds a line; the draft is kept per
 * `draftKey` in this browser until it is sent; while sending the box is locked and the
 * button says so; a failed send keeps the text and says why.
 */
export function Composer({
  label,
  draftKey,
  onSend,
  verb = "Send",
  hint,
  className,
}: ComposerProps) {
  const id = useId();
  // The text belongs to one draft key: a new key (another conversation) loads its own draft.
  const [draft, setDraft] = useState(() => ({ key: draftKey, text: loadDraft(draftKey) }));
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  if (draft.key !== draftKey) {
    setDraft({ key: draftKey, text: loadDraft(draftKey) });
    setError(null);
  }
  const text = draft.text;
  const change = (next: string) => {
    setDraft({ key: draftKey, text: next });
    saveDraft(draftKey, next);
  };
  const send = async () => {
    if (sending || text.trim() === "") return;
    const key = draftKey;
    setSending(true);
    setError(null);
    try {
      await onSend(text);
      saveDraft(key, "");
      setDraft((d) => (d.key === key ? { key, text: "" } : d));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSending(false);
    }
  };
  const submit = (e: SyntheticEvent) => {
    e.preventDefault();
    void send();
  };
  const keys = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
      e.preventDefault();
      void send();
    }
  };
  const mod = modKey();
  return (
    <form
      onSubmit={submit}
      aria-busy={sending}
      className={cn("flex flex-col gap-xs border-t border-rule bg-ground py-sm", className)}
    >
      <label htmlFor={id} className="sr-only">
        {label}
      </label>
      <div className="flex items-end gap-sm">
        <Textarea
          id={id}
          value={text}
          placeholder={label}
          readOnly={sending}
          onChange={(e) => change(e.target.value)}
          onKeyDown={keys}
          aria-describedby={`${id}-hint${error ? ` ${id}-error` : ""}`}
          {...(error ? { "aria-invalid": true } : {})}
          className="[field-sizing:content] max-h-60 min-h-11"
        />
        <Button variant="primary" type="submit" disabled={sending || text.trim() === ""}>
          {sending ? "Sending…" : verb}
        </Button>
      </div>
      {error ? (
        <p id={`${id}-error`} role="alert" className="text-meta font-semibold text-danger">
          Not sent: {error}. Your text is kept.
        </p>
      ) : null}
      <p id={`${id}-hint`} className="text-meta text-muted">
        {mod} + Enter sends; Enter adds a line.{hint ? ` ${hint}` : ""}
      </p>
    </form>
  );
}

/**
 * The quick replies an agent offered under its question: one secondary button each, in a
 * labelled group. Pressing one sends it as the answer.
 */
export function QuickReplies({
  options,
  onPick,
  disabled = false,
}: {
  options: string[];
  onPick: (option: string) => void;
  disabled?: boolean;
}) {
  if (options.length === 0) return null;
  return (
    <div role="group" aria-label="Quick replies" className="flex flex-wrap gap-xs">
      {options.map((o) => (
        <Button key={o} size="sm" disabled={disabled} onClick={() => onPick(o)}>
          {o}
        </Button>
      ))}
    </div>
  );
}
