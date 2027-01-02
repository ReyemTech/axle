import { useEffect, useRef } from "react";
import { goKey } from "./nav";

/** `g` then a page's key must come within this many ms (as the classic pages). */
export const GO_WINDOW = 1500;

export interface ShortcutHandlers {
  palette: () => void;
  help: () => void;
  go: (href: string) => void;
}

/** Whether the key went to a text field, where single keys are typing, not shortcuts. */
function typing(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName);
}

/**
 * The shell's keys (docs/web-ui.md, "Keyboard shortcuts"): `⌘K` / `Ctrl K` the palette,
 * `?` the list, `g` then a page's key. Single keys wait while you type in a field and while
 * a dialog is open; `Esc` is each dialog's own.
 */
export function useShortcuts(handlers: ShortcutHandlers) {
  const ref = useRef(handlers);
  useEffect(() => {
    ref.current = handlers;
  });
  useEffect(() => {
    let g = 0;
    const onKey = (e: KeyboardEvent) => {
      const h = ref.current;
      if ((e.metaKey || e.ctrlKey) && !e.altKey && e.key.toLowerCase() === "k") {
        e.preventDefault();
        h.palette();
        return;
      }
      if (e.metaKey || e.ctrlKey || e.altKey || e.defaultPrevented) return;
      if (typing(e.target) || document.querySelector('[role="dialog"], [role="alertdialog"]'))
        return;
      if (e.key === "?") {
        e.preventDefault();
        h.help();
        return;
      }
      const now = Date.now();
      if (g > 0 && now - g <= GO_WINDOW) {
        g = 0;
        const link = goKey(e.key);
        if (link) {
          e.preventDefault();
          h.go(link.href);
        }
        return;
      }
      g = e.key === "g" ? now : 0;
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);
}
