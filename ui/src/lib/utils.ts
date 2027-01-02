import { clsx, type ClassValue } from "clsx";
import { extendTailwindMerge } from "tailwind-merge";

// The DESIGN.md type styles are font sizes, so `text-meta` and `text-ink` do not collide.
const twMerge = extendTailwindMerge({
  extend: {
    theme: {
      text: [
        "page-title",
        "page-title-list",
        "headline",
        "emphasis",
        "title",
        "body",
        "meta",
        "label",
        "mono",
      ],
    },
  },
});

/** Joins class names, the later Tailwind utility winning a conflict (shadcn's `cn`). */
export function cn(...inputs: ClassValue[]): string {
  return twMerge(clsx(inputs));
}

/** Base UI props with `className` narrowed to a string, so primitives can merge it. */
export type Styled<P> = Omit<P, "className"> & { className?: string | undefined };
