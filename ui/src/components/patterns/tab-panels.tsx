import type { ReactNode } from "react";
import { Tab, Tabs, TabsList, TabsPanel } from "@/components/ui/tabs";

export interface TabPanel {
  value: string;
  /** The tab's words. */
  label: string;
  content: ReactNode;
}

/** Panels one at a time behind labelled tabs (a page's side panels on a phone). */
export function TabPanels({ label, tabs }: { label: string; tabs: TabPanel[] }) {
  return (
    <Tabs defaultValue={tabs[0]?.value}>
      <TabsList aria-label={label}>
        {tabs.map((t) => (
          <Tab key={t.value} value={t.value}>
            {t.label}
          </Tab>
        ))}
      </TabsList>
      {tabs.map((t) => (
        <TabsPanel key={t.value} value={t.value}>
          {t.content}
        </TabsPanel>
      ))}
    </Tabs>
  );
}
