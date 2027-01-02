// Moving work on: merging the stack, waking or dispatching an agent.
import { useState } from "react";
import { taskPost, useDispatchTargets } from "@/api/task";
import { ActionDialog } from "@/components/patterns/action-dialog";
import { DataTable } from "@/components/patterns/data-table";
import { CheckField, ChoiceField } from "@/components/patterns/fields";
import { mergeable, type MergeStatus, type TaskDetail } from "./state";
import { requestId, useTaskWrite, type ModalProps } from "./write";

type MergePr = MergeStatus["prs"][number];

const closeOn = (onClose: () => void) => (o: boolean) => {
  if (!o) onClose();
};

export function Merge({
  id,
  open,
  onClose,
  merge: live,
}: ModalProps & { merge: MergeStatus | undefined }) {
  // Kept across retries of this press, so a retry cannot merge twice.
  const [request] = useState(requestId);
  const [approve, setApprove] = useState(false);
  // The stack as reviewed: a live change meanwhile never carries the approval over to it.
  const [merge, setMerge] = useState(live);
  if (!merge && live) setMerge(live);
  const changed =
    merge !== undefined && live !== undefined && live.fingerprint !== merge.fingerprint;
  const write = useTaskWrite(id, {
    run: () =>
      taskPost("/v1/operator/tasks/{id}/merge", id, {
        request_id: request,
        fingerprint: merge?.fingerprint,
        approve_high_risk: approve,
      }),
    success: "Merge requested",
    failure: "Could not merge",
  });
  const label = merge?.button ?? "Merge";
  const ready = mergeable(merge);
  return (
    <ActionDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title="Merge"
      side="sheet"
      submitLabel={label}
      pending={write.isPending}
      disabled={!ready || changed || (merge?.approval_required === true && !approve)}
      {...(changed
        ? {
            secondary: {
              label: "Review the new stack",
              onSelect: () => {
                setMerge(live);
                setApprove(false);
              },
            },
          }
        : {})}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      {changed ? (
        <p className="text-body font-semibold text-warn" role="status">
          The stack changed since you opened this: review it again before merging.
        </p>
      ) : null}
      {merge ? (
        <>
          <p className="text-body">
            {ready
              ? `${merge.ready} of ${merge.total} open PRs are ready. Merging runs bottom first; GitHub uses the method the repository allows.`
              : `Not ready: ${merge.reasons.join("; ") || merge.state}.`}
          </p>
          <DataTable<MergePr>
            caption="The stack, bottom first"
            rows={merge.prs}
            rowKey={(p) => `${p.repo}#${p.number}`}
            empty="No open PR."
            columns={[
              {
                key: "pr",
                header: "PR",
                cell: (p) => (
                  <a
                    className="text-accent-text underline"
                    href={p.url}
                    target="_blank"
                    rel="noopener noreferrer"
                  >
                    #{p.number} {p.title}
                  </a>
                ),
              },
              { key: "state", header: "Checks", cell: (p) => p.state },
              { key: "risk", header: "Risk", cell: (p) => p.risk },
              { key: "run", header: "In this merge", cell: (p) => (p.in_run ? "yes" : "no") },
            ]}
          />
          {merge.approval_required ? (
            <CheckField
              label="Also approve the high-risk changes"
              checked={approve}
              onChange={setApprove}
            />
          ) : null}
        </>
      ) : (
        <p className="text-body text-muted" role="status">
          Reading the stack…
        </p>
      )}
    </ActionDialog>
  );
}

const HOLDER = "holder";

export function Wake({ id, open, onClose, d }: ModalProps & { d: TaskDetail }) {
  const targets = useDispatchTargets(id, open);
  const [request] = useState(requestId);
  const held = d.task.owner_agent_id != null;
  const [pick, setPick] = useState(held ? HOLDER : "");
  const write = useTaskWrite(id, {
    run: () =>
      taskPost("/v1/operator/tasks/{id}/wake", id, {
        request_id: request,
        ...(pick === HOLDER ? { target: HOLDER } : { agent: pick }),
      }),
    success: "Wake sent",
    failure: "Could not wake an agent",
  });
  const options = [
    ...(held ? [{ value: HOLDER, label: "The holder" }] : []),
    ...(targets.data?.agents ?? []).map((a) => ({
      value: a.agent,
      label: `${a.host}/${a.harness}`,
    })),
  ];
  return (
    <ActionDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title="Wake"
      submitLabel="Wake"
      pending={write.isPending}
      disabled={pick === ""}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      {options.length > 0 ? (
        <ChoiceField label="Who" value={pick} onChange={setPick} options={options} />
      ) : (
        <p className="text-body text-muted" role="status">
          {targets.isPending ? "Reading live agents…" : "No live agent can take it now."}
        </p>
      )}
    </ActionDialog>
  );
}

export function Dispatch({ id, open, onClose }: ModalProps) {
  const targets = useDispatchTargets(id, open);
  const [request] = useState(requestId);
  const [pick, setPick] = useState("");
  const agents = targets.data?.agents ?? [];
  const fleet = targets.data?.fleet ?? [];
  const target = () => {
    const [kind, a = "", b = ""] = pick.split("|");
    return kind === "agent"
      ? { type: "agent", agent: a }
      : { type: "fleet", harness: a, node: b === "" ? null : b };
  };
  const write = useTaskWrite(id, {
    run: () =>
      taskPost("/v1/operator/tasks/{id}/dispatch", id, { request_id: request, target: target() }),
    success: "Dispatched",
    failure: "Could not dispatch",
  });
  const options = [
    ...agents.map((a) => ({ value: `agent|${a.agent}`, label: `${a.host}/${a.harness} (live)` })),
    ...fleet.map((f) => ({
      value: `fleet|${f.harness}|${f.node}`,
      label: `${f.node}: new ${f.harness} session`,
    })),
  ];
  return (
    <ActionDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title="Dispatch"
      submitLabel="Dispatch"
      pending={write.isPending}
      disabled={pick === ""}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      {options.length > 0 ? (
        <ChoiceField label="To" value={pick} onChange={setPick} options={options} />
      ) : (
        <p className="text-body text-muted" role="status">
          {targets.isPending
            ? "Reading live agents and fleet nodes…"
            : "No live agent or fleet node can take it now."}
        </p>
      )}
    </ActionDialog>
  );
}
