import { useState } from "react";
import { setDensity, useSetTheme, type Density, type Theme } from "@/api/shell";
import { csrfToken } from "@/api/client";
import { toast } from "@/components/ui/toast";
import type { MenuAction } from "@/components/ui/dropdown-menu";

/** What `<html>` says now: the server sets both before the app starts. */
export function currentDisplay(root: HTMLElement = document.documentElement): {
  theme: Theme;
  density: Density;
} {
  const t = root.dataset.theme;
  return {
    theme: t === "light" || t === "dark" ? t : "system",
    density: root.dataset.density === "compact" ? "compact" : "comfortable",
  };
}

export function applyTheme(theme: Theme, root: HTMLElement = document.documentElement) {
  if (theme === "system") root.removeAttribute("data-theme");
  else root.dataset.theme = theme;
}

const THEME_ACTION: Record<Theme, string> = {
  system: "Follow the system theme",
  light: "Use the light theme",
  dark: "Use the dark theme",
};
const DENSITY_ACTION: Record<Density, string> = {
  comfortable: "Use comfortable density",
  compact: "Use compact density",
};

/**
 * The Display switches, only the ones that change something (State-Driven Actions). The
 * theme is the owner's `ui.theme` setting (as Settings writes it), the density this
 * browser's cookie (as the Board's switch); `<html>` changes at once.
 */
export function useDisplay(): { actions: MenuAction[]; label: string } {
  const [display, setDisplay] = useState(() => currentDisplay());
  const saveTheme = useSetTheme();
  const themes = (["light", "dark", "system"] as Theme[]).filter((t) => t !== display.theme);
  const other: Density = display.density === "compact" ? "comfortable" : "compact";
  const actions: MenuAction[] = [
    ...themes.map((t) => ({
      label: THEME_ACTION[t],
      onSelect: () => {
        const before = display.theme;
        applyTheme(t);
        setDisplay({ ...display, theme: t });
        saveTheme.mutate(t, {
          onError: () => {
            applyTheme(before);
            setDisplay((d) => ({ ...d, theme: before }));
          },
        });
      },
    })),
    {
      label: DENSITY_ACTION[other],
      onSelect: () => {
        document.documentElement.dataset.density = other;
        setDisplay({ ...display, density: other });
        // The preview has no classic routes: the choice then lasts for this page only.
        if (csrfToken() === null) return;
        setDensity(other).catch((e: unknown) =>
          toast("error", "Could not save the density", e instanceof Error ? e.message : undefined)
        );
      },
    },
  ];
  const label = `${display.theme === "system" ? "System" : display.theme === "light" ? "Light" : "Dark"} theme, ${display.density}`;
  return { actions, label };
}
