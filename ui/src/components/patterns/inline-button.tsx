import type { ReactNode } from "react";
import { Button } from "@/components/ui/button";

/**
 * A small button inside a panel that changes only what the panel shows (Show older
 * history), never the task: actions live in the head card (The State-Driven Actions Rule).
 */
export function InlineButton({
  children,
  onClick,
  disabled = false,
}: {
  children: ReactNode;
  onClick: () => void;
  disabled?: boolean;
}) {
  return (
    <Button size="sm" variant="ghost" disabled={disabled} onClick={onClick}>
      {children}
    </Button>
  );
}
