import { BarChart } from "@/components/patterns/bar-chart";
import { DataTable } from "@/components/patterns/data-table";
import { HeadActions } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { StatGrid } from "@/components/patterns/stat-grid";
import { toast } from "@/components/ui/toast";
import { sampleRow, usageColumns } from "./patterns";
import { Section } from "./section";

const actions = [
  { label: "Start", primary: true, onSelect: () => toast("success", "Started") },
  { label: "Plan this", onSelect: () => toast("success", "Planning") },
  { label: "Details…", onSelect: () => toast("success", "Details") },
];

const stats = [
  { label: "Input", value: "1.2M", detail: "1,204,311 tokens" },
  { label: "Output", value: "84.0k" },
  { label: "API-equivalent cost", value: "$12.34" },
];

const bars = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].map((label, i) => ({
  key: label,
  label,
  value: [4, 9, 2, 7, 12, 0, 5][i] ?? 0,
}));

/** The page parts at desktop width and in a 390px frame (a phone): the same components. */
function Parts() {
  return (
    <div className="flex w-full flex-col gap-md">
      <PageHead title="Backlog" meta="12 tasks" actions={<HeadActions actions={actions} />} />
      <StatGrid label="Sample totals" stats={stats} />
      <BarChart label="Sample tokens per day" bars={bars} />
      <DataTable
        caption="Sample rows"
        columns={usageColumns}
        rows={[sampleRow, { ...sampleRow, key: "github.com/reyemtech/iac", requests: 12 }]}
        rowKey={(r) => r.key ?? "none"}
        empty="No rows"
      />
    </div>
  );
}

export function SmallScreens() {
  return (
    <>
      <Section title="HeadActions, StatGrid and BarChart">
        <div className="@container w-full">
          <Parts />
        </div>
      </Section>
      <Section title="At a phone width (390px)">
        <div
          data-testid="phone-frame"
          className="@container w-[390px] max-w-full rounded-lg border border-rule-strong bg-ground p-md"
        >
          <Parts />
        </div>
      </Section>
    </>
  );
}
