import { useState } from "react";
import type { components } from "@/api/schema";
import { useProjects, useUsageBreakdown, type UsageGroup } from "@/api/usage";
import { BarChart } from "@/components/patterns/bar-chart";
import { DataTable, type Column } from "@/components/patterns/data-table";
import { EmptyState } from "@/components/patterns/empty-state";
import { HeadActions } from "@/components/patterns/head-actions";
import { PageHead } from "@/components/patterns/page-head";
import { SelectField } from "@/components/patterns/select-field";
import { StatGrid } from "@/components/patterns/stat-grid";
import { Shell } from "@/components/patterns/shell";
import { compact, exact, notPriced, percent, rowCost, totalCost, utcDay } from "@/lib/format";
import { projectLabel } from "@/lib/project";

type Row = components["schemas"]["UsageView"];
type Dimension = Exclude<UsageGroup, "day">;

const RANGES = [
  { value: "7", label: "Last 7 days" },
  { value: "30", label: "Last 30 days" },
  { value: "90", label: "Last 90 days" },
  { value: "365", label: "Last 12 months" },
];
const GROUPS: { value: Dimension; label: string }[] = [
  { value: "project", label: "Project" },
  { value: "model", label: "Model" },
  { value: "harness", label: "Harness" },
  { value: "host", label: "Host" },
];

const tokens = (r: Row) => r.input + r.output + r.cache_write + r.cache_read;

/** The filters live in the query string, so a view can be bookmarked (as the classic page). */
function initial(): { days: number; group: Dimension } {
  const q = new URLSearchParams(window.location.search);
  const days = RANGES.find((r) => r.value === q.get("days"))?.value ?? "7";
  const group = GROUPS.find((g) => g.value === q.get("group"))?.value ?? "project";
  return { days: Number(days), group };
}

function remember(days: number, group: Dimension) {
  const url = new URL(window.location.href);
  url.searchParams.set("days", String(days));
  url.searchParams.set("group", group);
  window.history.replaceState(null, "", url);
}

function sum(rows: Row[]) {
  const total = {
    input: 0,
    output: 0,
    cache_write: 0,
    cache_read: 0,
    cost_micros: 0,
    est: 0,
    requests: 0,
    unpriced: 0,
  };
  for (const r of rows) {
    total.input += r.input;
    total.output += r.output;
    total.cache_write += r.cache_write;
    total.cache_read += r.cache_read;
    total.cost_micros += r.cost_micros;
    total.est += r.estimated_cost_micros;
    total.requests += r.requests;
    total.unpriced += r.unpriced;
  }
  return total;
}

/**
 * `/ui/usage`: token use and its API-equivalent cost over a range, per UTC day and by one
 * dimension. Read-only; its data is the operator API's `usage/breakdown`.
 */
export function UsagePage() {
  const [{ days, group }, setView] = useState(initial);
  const perDay = useUsageBreakdown(days, "day");
  const byGroup = useUsageBreakdown(days, group);
  const projects = useProjects();
  const change = (next: { days: number; group: Dimension }) => {
    remember(next.days, next.group);
    setView(next);
  };

  const dayRows = perDay.data?.rows ?? [];
  const total = sum(dayRows);
  const allTokens = total.input + total.output + total.cache_write + total.cache_read;
  const names = new Map(
    (projects.data?.projects ?? []).map((p) => [p.id, projectLabel(p.key, p.display_name).text])
  );
  const name = (r: Row) =>
    r.key === null || r.key === undefined
      ? group === "project"
        ? "no project"
        : "none"
      : group === "project"
        ? (names.get(r.key) ?? r.key)
        : r.key;
  const groupLabel = GROUPS.find((g) => g.value === group)?.label ?? "Project";
  const groupCost = (byGroup.data?.rows ?? []).reduce((n, r) => n + r.cost_micros, 0);
  const groupUnpriced = (byGroup.data?.rows ?? []).some((r) => r.unpriced > 0);

  const dayColumns: Column<Row>[] = [
    { key: "day", header: "Day (UTC)", cell: (r) => utcDay(r.key ?? "") },
    { key: "tokens", header: "Tokens", cell: (r) => compact(tokens(r)), numeric: true },
    { key: "cost", header: "API-equivalent cost", cell: rowCost, numeric: true },
  ];
  const groupColumns: Column<Row>[] = [
    { key: "name", header: groupLabel, cell: name },
    { key: "requests", header: "Requests", cell: (r) => exact(r.requests), numeric: true },
    { key: "input", header: "Input", cell: (r) => compact(r.input), numeric: true },
    { key: "output", header: "Output", cell: (r) => compact(r.output), numeric: true },
    { key: "cw", header: "Cache write", cell: (r) => compact(r.cache_write), numeric: true },
    { key: "cr", header: "Cache read", cell: (r) => compact(r.cache_read), numeric: true },
    { key: "cost", header: "API-equivalent cost", cell: rowCost, numeric: true },
    {
      key: "share",
      // With unpriced requests the share is of the priced cost only, as on the classic page.
      header: groupUnpriced ? "Share of priced cost" : "Share of cost",
      cell: (r) => (notPriced(r) ? "Not priced" : percent(r.cost_micros, groupCost)),
      numeric: true,
    },
  ];

  const failed = perDay.error ?? byGroup.error;
  return (
    <Shell>
      <PageHead
        title="Usage"
        meta="Tokens your agents' harnesses reported, and what they would cost at API prices. Days are UTC; subscription use is estimated, not billed per token."
        actions={
          <HeadActions
            actions={[
              {
                label: "Refresh",
                primary: true,
                onSelect: () => {
                  void perDay.refetch();
                  void byGroup.refetch();
                },
              },
              {
                label: "Open the classic page",
                onSelect: () => {
                  window.location.assign("/ui/usage?classic=1");
                },
              },
            ]}
          />
        }
      />
      <div className="grid grid-cols-1 gap-md @min-[40rem]:grid-cols-[repeat(2,minmax(0,16rem))]">
        <SelectField
          label="Range"
          options={RANGES}
          value={String(days)}
          onValueChange={(v) => change({ days: Number(v), group })}
        />
        <SelectField
          label="Group by"
          options={GROUPS}
          value={group}
          onValueChange={(v) => change({ days, group: v as Dimension })}
        />
      </div>
      {failed ? (
        <EmptyState title="Usage could not be read" body={failed.message} />
      ) : (
        <>
          <StatGrid
            label="Totals"
            stats={[
              {
                label: "Input",
                value: compact(total.input),
                detail: `${exact(total.input)} tokens`,
              },
              {
                label: "Output",
                value: compact(total.output),
                detail: `${exact(total.output)} tokens`,
              },
              { label: "Cache write", value: compact(total.cache_write) },
              { label: "Cache read", value: compact(total.cache_read) },
              { label: "API-equivalent cost", value: totalCost(total) },
              { label: "Of which subscription (est.)", value: totalCost(total, total.est) },
              {
                label: "Requests",
                value: exact(total.requests),
                ...(total.unpriced > 0 ? { detail: `${exact(total.unpriced)} not priced` } : {}),
              },
            ]}
          />
          <section aria-labelledby="usage-per-day" className="flex flex-col gap-sm">
            <h2 id="usage-per-day" className="font-display text-headline">
              Per day
            </h2>
            {dayRows.length > 0 ? (
              <BarChart
                label={`Tokens per UTC day: ${compact(allTokens)} in all, ${totalCost(total)}`}
                bars={dayRows.map((r) => ({
                  key: r.key ?? "",
                  label: utcDay(r.key ?? ""),
                  value: tokens(r),
                }))}
              />
            ) : null}
            <DataTable
              caption="Usage per day"
              columns={dayColumns}
              rows={[...dayRows].reverse()}
              rowKey={(r) => r.key ?? ""}
              empty="No usage in this range."
              loading={perDay.isPending}
            />
          </section>
          <section aria-labelledby="usage-by-group" className="flex flex-col gap-sm">
            <h2 id="usage-by-group" className="font-display text-headline">
              By {groupLabel.toLowerCase()}
            </h2>
            <p className="text-meta text-muted">Most expensive first.</p>
            <DataTable
              caption={`Usage by ${groupLabel.toLowerCase()}`}
              columns={groupColumns}
              rows={byGroup.data?.rows ?? []}
              rowKey={(r) => r.key ?? "none"}
              empty="No usage in this range."
              loading={byGroup.isPending}
            />
          </section>
        </>
      )}
    </Shell>
  );
}
