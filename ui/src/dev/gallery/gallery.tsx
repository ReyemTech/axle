import { useEffect, useState } from "react";
import { PageHead } from "@/components/patterns/page-head";
import { Shell } from "@/components/patterns/shell";
import { RadioGroup, RadioItem } from "@/components/ui/radio-group";
import { Cards } from "./cards";
import { Patterns } from "./patterns";
import { Primitives } from "./primitives";
import { SmallScreens } from "./small-screens";

type Theme = "system" | "light" | "dark";
type Density = "comfortable" | "compact";

/**
 * `/ui/dev/gallery`: every primitive and pattern in every state. The theme and density
 * switches stand in for the attributes the server sets on <html>.
 */
export function Gallery() {
  const [theme, setTheme] = useState<Theme>("system");
  const [density, setDensity] = useState<Density>("comfortable");
  useEffect(() => {
    const root = document.documentElement;
    if (theme === "system") root.removeAttribute("data-theme");
    else root.dataset.theme = theme;
    root.dataset.density = density;
  }, [theme, density]);
  return (
    <Shell>
      <PageHead
        title="Component gallery"
        meta="Every primitive and pattern of the React UI."
        actions={
          <>
            <RadioGroup
              aria-label="Theme"
              value={theme}
              onValueChange={(v) => setTheme(v as Theme)}
              className="flex-row flex-wrap gap-md"
            >
              <RadioItem value="system">System theme</RadioItem>
              <RadioItem value="light">Light</RadioItem>
              <RadioItem value="dark">Dark</RadioItem>
            </RadioGroup>
            <RadioGroup
              aria-label="Density"
              value={density}
              onValueChange={(v) => setDensity(v as Density)}
              className="flex-row flex-wrap gap-md"
            >
              <RadioItem value="comfortable">Comfortable</RadioItem>
              <RadioItem value="compact">Compact</RadioItem>
            </RadioGroup>
          </>
        }
      />
      <h2 className="font-display text-headline">Primitives</h2>
      <Primitives />
      <h2 className="font-display text-headline">Patterns</h2>
      <Patterns />
      <Cards />
      <h2 className="font-display text-headline">Small screens</h2>
      <SmallScreens />
    </Shell>
  );
}
