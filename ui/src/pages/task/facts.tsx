import { useProjects } from "@/api/usage";
import { StateLabel } from "@/components/patterns/state-label";
import { left } from "@/lib/format";
import { projectLabel } from "@/lib/project";
import { agentName } from "./panels";
import { stateWords, type MergeStatus, type TaskDetail, type TaskState } from "./state";

function lease(d: TaskDetail, state: TaskState): string {
  const t = d.task;
  if (t.lease_expires_at) return left(t.lease_expires_at);
  if (!t.owner_agent_id) return "none";
  if (state === "plan_waiting") return "paused while the plan waits";
  if (t.status === "blocked") return "paused while blocked";
  if (t.status === "review") return "does not expire in review";
  return "does not expire";
}

function delivery(d: TaskDetail, merge: MergeStatus | undefined): string {
  const pr = d.prs.find((p) => p.state === "open") ?? d.prs[0];
  if (!pr) return "none yet";
  const stacked = merge?.prs.find((m) => m.number === pr.number);
  return `PR #${pr.number ?? "?"} · ${pr.state === "open" ? (stacked?.state ?? "open") : pr.state}`;
}

/** The head card's facts, as plain text label and value pairs that wrap on a phone. */
export function Facts({
  d,
  state,
  merge,
}: {
  d: TaskDetail;
  state: TaskState;
  merge: MergeStatus | undefined;
}) {
  const projects = useProjects();
  const p = projects.data?.projects.find((x) => x.id === d.task.project_id);
  const w = stateWords(state);
  const facts: [string, React.ReactNode][] = [
    ["State", <StateLabel key="s" aspect={w.aspect} label={w.label} />],
    ["Project", p ? projectLabel(p.key, p.display_name).text : "…"],
    [
      "Held by",
      d.task.owner_agent_id ? (
        <span className="font-mono">{agentName(d, d.task.owner_agent_id)}</span>
      ) : (
        "nobody"
      ),
    ],
    ["Lease", lease(d, state)],
    ["Delivery", delivery(d, merge)],
    ["Priority", d.task.priority],
    ["Size", d.task.size],
  ];
  return (
    <dl className="flex flex-wrap gap-x-lg gap-y-xs text-meta">
      {facts.map(([label, value]) => (
        <div key={label} className="flex items-baseline gap-xs">
          <dt className="text-muted">{label}</dt>
          <dd className="font-semibold">{value}</dd>
        </div>
      ))}
    </dl>
  );
}
