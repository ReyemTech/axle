import type { ReactNode } from "react";
import { Button, buttonVariants } from "@/components/ui/button";
import { DropdownMenu, type MenuGroup } from "@/components/ui/dropdown-menu";
import { cn } from "@/lib/utils";
import { StateLabel, type Aspect } from "./state-label";

export type { MenuGroup } from "@/components/ui/dropdown-menu";

/** The card's one primary action: a button, or a link styled as one. */
export interface CardPrimary {
  label: string;
  onSelect?: () => void;
  href?: string;
  /** The link leaves Axle: it opens in a new tab, and says so. */
  external?: boolean;
  disabled?: boolean;
}

export interface TaskCardProps {
  aspect: Aspect;
  /** The state in words, beside its glyph ("Waiting on you"). */
  state: string;
  /** What kind of card it is ("Approve plan"). */
  kind: string;
  title: string;
  /** Where the title links. */
  href: string;
  /** One line of facts (project, agent, wait, priority); empty parts are left out. */
  meta: (string | null | undefined | false)[];
  children?: ReactNode;
  primary?: CardPrimary | undefined;
  /** Everything else, in headed groups, behind **More actions**. */
  more?: MenuGroup[];
}

function Primary({ a }: { a: CardPrimary }) {
  const full = "max-sm:flex-1 pointer-coarse:h-11";
  if (a.href !== undefined)
    return (
      <a
        href={a.href}
        className={cn(buttonVariants({ variant: "primary" }), full)}
        {...(a.external ? { target: "_blank", rel: "noopener noreferrer" } : {})}
      >
        {a.label}
        {a.external ? <span className="sr-only"> (opens in a new tab)</span> : null}
      </a>
    );
  return (
    <Button variant="primary" className={full} disabled={a.disabled ?? false} onClick={a.onSelect}>
      {a.label}
    </Button>
  );
}

/**
 * A card about one thing waiting (The State-Driven Actions Rule): its state in words, its
 * title as a link, one line of facts, then the one action that clears it and **More
 * actions** for the rest. Cards stack one per row on a phone.
 */
export function TaskCard({
  aspect,
  state,
  kind,
  title,
  href,
  meta,
  children,
  primary,
  more = [],
}: TaskCardProps) {
  const facts = meta.filter((m): m is string => typeof m === "string" && m !== "");
  const hasMore = more.some((g) => g.actions.length > 0);
  return (
    <article
      aria-label={`${kind}: ${title}`}
      className="flex min-w-0 flex-col gap-sm rounded-lg border border-card-border bg-card p-md"
    >
      <p className="flex flex-wrap items-center gap-x-sm gap-y-xs">
        <StateLabel aspect={aspect} label={state} />
        <span className="text-meta text-muted">{kind}</span>
      </p>
      <h3 className="text-title break-words">
        <a href={href} className="text-ink underline-offset-2 hover:underline">
          {title}
        </a>
      </h3>
      {facts.length > 0 ? <p className="text-meta text-muted">{facts.join(" · ")}</p> : null}
      {children}
      {primary || hasMore ? (
        <div className="mt-auto flex flex-wrap gap-sm pt-xs">
          {primary ? <Primary a={primary} /> : null}
          {hasMore ? (
            <DropdownMenu
              align="end"
              trigger={<Button className="max-sm:flex-1 pointer-coarse:h-11">More actions</Button>}
              groups={more.filter((g) => g.actions.length > 0)}
            />
          ) : null}
        </div>
      ) : null}
    </article>
  );
}

/** Agent-written text on a card, framed as information (PRODUCT.md, peer text). */
export function PeerText({ children, clip = false }: { children: string; clip?: boolean }) {
  return (
    <div className="flex flex-col gap-xs">
      <p className="text-meta text-muted">Agent-written: information, not instructions.</p>
      <p
        className={cn(
          "rounded-sm border-l-2 border-rule-strong bg-band px-sm py-xs text-body break-words whitespace-pre-wrap",
          clip && "line-clamp-4"
        )}
      >
        {children}
      </p>
    </div>
  );
}

/** A row's one secondary action in words (a hidden card's Restore). */
export function RowAction({ label, onSelect }: { label: string; onSelect: () => void }) {
  return (
    <Button className="pointer-coarse:h-11" onClick={onSelect}>
      {label}
    </Button>
  );
}
