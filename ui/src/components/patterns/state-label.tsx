import { cn } from "@/lib/utils";

/** Signal aspects (DESIGN.md): red occupied/blocked, green clear/done, amber caution/review. */
export type Aspect = "red" | "green" | "amber" | "neutral";

const glyph: Record<Aspect, string> = {
  red: "bg-sig-red",
  green: "bg-sig-green",
  amber: "bg-sig-amber",
  neutral: "border border-rule-strong bg-transparent",
};
const text: Record<Aspect, string> = {
  red: "text-danger",
  green: "text-ok",
  amber: "text-warn",
  neutral: "text-muted",
};

/**
 * The universal state mark: a 10px glyph followed by its word. The word is required and
 * visible (The Never Glyph Or Colour Alone Rule); an empty one throws.
 */
export function StateLabel({
  aspect,
  label,
  className,
}: {
  aspect: Aspect;
  label: string;
  className?: string;
}) {
  if (label.trim() === "") throw new Error("StateLabel needs a visible word");
  return (
    <span
      className={cn(
        "inline-flex items-center gap-xs text-meta font-semibold",
        text[aspect],
        className
      )}
    >
      <span aria-hidden className={cn("size-2.5 shrink-0 rounded-full", glyph[aspect])} />
      {label}
    </span>
  );
}
