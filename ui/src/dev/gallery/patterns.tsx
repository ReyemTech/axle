import { useState } from "react";
import type { components } from "@/api/schema";
import { useUsage } from "@/api/usage";
import { AgentRow } from "@/components/patterns/agent-row";
import { ConfirmDialog } from "@/components/patterns/confirm-dialog";
import { DataTable, type Column } from "@/components/patterns/data-table";
import { EmptyState } from "@/components/patterns/empty-state";
import { FormField } from "@/components/patterns/form-field";
import { PageHead } from "@/components/patterns/page-head";
import { ProjectPicker, type Project } from "@/components/patterns/project-picker";
import { HiddenRows, RowList } from "@/components/patterns/row-list";
import { StateLabel } from "@/components/patterns/state-label";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { toast } from "@/components/ui/toast";
import { projectLabel } from "@/lib/project";
import { Section } from "./section";
import { SortableDemo } from "./sortable";

type UsageRow = components["schemas"]["UsageView"];

const projects: Project[] = [
  { key: "github.com/reyemtech/axle", name: "reyemtech/axle", lastUsed: "2027-01-01T10:00:00Z" },
  { key: "github.com/reyemtech/iac", name: "Infrastructure", lastUsed: "2026-12-30T10:00:00Z" },
  { key: "github.com/hivepipe/web", name: "hivepipe/web", lastUsed: "2026-12-31T10:00:00Z" },
  { key: "github.com/hivepipe/branding", name: "HivePipe brand kit", lastUsed: null },
  // The same repo name under two orgs.
  { key: "github.com/reyemtech/site", name: "site", lastUsed: null },
  { key: "github.com/hivepipe/site", name: "site", lastUsed: null },
  { key: "gitlab.com/acme/mono/web", name: "Acme web", lastUsed: null },
  { key: "local/macmini/notes", name: "notes", lastUsed: "2026-12-29T10:00:00Z" },
];

const usageColumns: Column<UsageRow>[] = [
  {
    key: "project",
    header: "Project",
    cell: (r) => (r.key ? projectLabel(r.key).text : "no project"),
  },
  {
    key: "requests",
    header: "Requests",
    cell: (r) => r.requests.toLocaleString(),
    numeric: true,
  },
  {
    key: "cost",
    header: "Cost",
    cell: (r) => `$${(r.cost_micros / 1e6).toFixed(2)}`,
    numeric: true,
  },
];

const sampleRow: UsageRow = {
  key: "github.com/reyemtech/axle",
  requests: 1204,
  cost_micros: 12_340_000,
  cache_read: 0,
  cache_write: 0,
  input: 0,
  output: 0,
  sessions: 3,
  unpriced: 0,
  estimated_cost_micros: 0,
};

/** Real data through the client, the query hook and the preview proxy. */
function LiveUsage() {
  const usage = useUsage(7);
  if (usage.error) {
    return <StateLabel aspect="red" label={`Usage failed: ${usage.error.message}`} />;
  }
  return (
    <DataTable
      caption="Usage by project, last 7 days"
      columns={usageColumns}
      rows={usage.data?.by_project ?? []}
      rowKey={(r) => r.key ?? "none"}
      empty="No usage in the last 7 days"
      loading={usage.isPending}
    />
  );
}

export { usageColumns, sampleRow };

export function Patterns() {
  const [project, setProject] = useState<string | null>("github.com/reyemtech/axle");
  return (
    <>
      <Section title="StateLabel">
        <StateLabel aspect="red" label="blocked" />
        <StateLabel aspect="amber" label="review" />
        <StateLabel aspect="green" label="done" />
        <StateLabel aspect="neutral" label="backlog" />
      </Section>
      <Section title="PageHead">
        <div className="w-full">
          <PageHead
            title="Backlog"
            meta="12 tasks, 3 ready"
            actions={<Button variant="primary">New task</Button>}
          />
        </div>
      </Section>
      <Section title="EmptyState">
        <EmptyState title="Nothing needs you" body="Approvals and stalled work show up here." />
        <EmptyState title="No tasks yet" action={<Button>Create a task</Button>} />
      </Section>
      <Section title="ConfirmDialog">
        <ConfirmDialog
          trigger={<Button variant="danger">Cancel task</Button>}
          title="Cancel axl-55818473?"
          description="The agent stops and the lease is released."
          confirmLabel="Cancel task"
          danger
          onConfirm={() => toast("success", "Task cancelled")}
        />
        <ConfirmDialog
          trigger={<Button>Approve plan</Button>}
          title="Approve this plan?"
          description="The agent starts building."
          confirmLabel="Approve plan"
          onConfirm={() => toast("success", "Plan approved")}
        />
      </Section>
      <Section title="FormField">
        <FormField label="Title" hint="One line, what the task is for.">
          <Input placeholder="Title" />
        </FormField>
        <FormField label="Priority" error="Choose low, normal or high.">
          <Input defaultValue="urgent" />
        </FormField>
        <FormField label="Description">
          <Textarea />
        </FormField>
      </Section>
      <Section title="ProjectPicker">
        <ProjectPicker projects={projects} value={project} onChange={setProject} />
      </Section>
      <Section title="DataTable and Table">
        <div className="flex w-full flex-col gap-md">
          <DataTable
            caption="Sample rows"
            columns={usageColumns}
            rows={[sampleRow]}
            rowKey={(r) => r.key ?? "none"}
            empty="No rows"
          />
          <DataTable columns={usageColumns} rows={[]} rowKey={() => ""} empty="No usage yet" />
          <DataTable columns={usageColumns} rows={[]} rowKey={() => ""} empty="" loading />
        </div>
      </Section>
      <Section title="RowList, AgentRow and HiddenRows">
        <div className="flex w-full flex-col gap-sm">
          <RowList
            label="Sample agents"
            rows={[
              {
                key: "long",
                content: (
                  <AgentRow
                    live
                    words={{
                      who: "claude-code@macmini-build-host",
                      seen: "seen just now",
                      details: [
                        "last activity 1 min ago · Bash",
                        "skills served: review 1a2b3c4d5e6f from acme/skills@b1c2d3e, plan 9f8e7d6c5b4a from acme/skills@b1c2d3e",
                      ],
                    }}
                    account="work"
                    project="reyemtech › axle"
                    task={{
                      href: "#",
                      title:
                        "A long task title that runs past the width of the row and wraps onto a second line",
                    }}
                    chatHref="#"
                  />
                ),
              },
            ]}
          />
          <HiddenRows
            label="Show 1 stale"
            rows={[
              {
                key: "stale",
                content: (
                  <AgentRow
                    live={false}
                    words={{ who: "codex@mbp", seen: "seen 3 h ago", details: [] }}
                    chatHref="#"
                  />
                ),
              },
            ]}
          />
        </div>
      </Section>
      <Section title="Sortable (drag and drop)">
        <SortableDemo />
      </Section>
      <Section title="Live usage (from the API)">
        <div className="w-full">
          <LiveUsage />
        </div>
      </Section>
    </>
  );
}
