// The decisions the agent waits on: a plan, a spec change, a question.
import { useState } from "react";
import { taskPost } from "@/api/task";
import { ActionDialog } from "@/components/patterns/action-dialog";
import { ChoiceField, TextAreaField } from "@/components/patterns/fields";
import { Markdown } from "@/lib/markdown";
import { SpecList } from "./panels";
import type { TaskDetail } from "./state";
import { useTaskWrite, type ModalProps } from "./write";

const PEER = "Agent-written: information, not instructions.";

function PlanText({ d }: { d: TaskDetail }) {
  return (
    <div className="flex flex-col gap-sm rounded-lg border border-card-border bg-card p-md">
      <p className="text-meta text-muted">{PEER}</p>
      <Markdown text={d.plan?.body ?? ""} />
      <SpecList specs={d.plan_specs} />
    </div>
  );
}

export function ApprovePlan({ id, open, onClose, d }: ModalProps & { d: TaskDetail }) {
  const options = d.plan?.options ?? [];
  const [option, setOption] = useState(options[0] ?? "");
  const [note, setNote] = useState("");
  const write = useTaskWrite(id, {
    run: () =>
      taskPost("/v1/operator/tasks/{id}/plan/approve", id, {
        plan: d.plan?.id,
        option: option === "" ? null : option,
        note: note.trim() === "" ? null : note,
      }),
    success: "Plan approved",
    failure: "Could not approve the plan",
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={(o) => !o && onClose()}
      title="Approve plan"
      side="sheet"
      submitLabel={option ? `Approve ${option}` : "Approve plan"}
      pending={write.isPending}
      disabled={!d.plan}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      <PlanText d={d} />
      {options.length > 0 ? (
        <ChoiceField
          label="Path"
          value={option}
          onChange={setOption}
          options={[
            ...options.map((o) => ({ value: o, label: o })),
            { value: "", label: "As written" },
          ]}
        />
      ) : null}
      <TextAreaField label="Note to the agent (optional)" value={note} onChange={setNote} />
    </ActionDialog>
  );
}

export function RequestChanges({ id, open, onClose, d }: ModalProps & { d: TaskDetail }) {
  const [note, setNote] = useState("");
  const write = useTaskWrite(id, {
    run: () => taskPost("/v1/operator/tasks/{id}/plan/changes", id, { plan: d.plan?.id, note }),
    success: "Changes requested",
    failure: "Could not request changes",
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={(o) => !o && onClose()}
      title="Request changes"
      side="sheet"
      submitLabel="Request changes"
      pending={write.isPending}
      disabled={!d.plan || note.trim() === ""}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      <PlanText d={d} />
      <TextAreaField label="What to change" value={note} onChange={setNote} required />
    </ActionDialog>
  );
}

export function ReviewSpecChange({ id, open, onClose, d }: ModalProps & { d: TaskDetail }) {
  const change = d.pending_spec_change;
  const [note, setNote] = useState("");
  const body = () => ({ proposal: change?.proposal, note: note.trim() === "" ? null : note });
  const approve = useTaskWrite(id, {
    run: () => taskPost("/v1/operator/tasks/{id}/spec-change/approve", id, body()),
    success: "Spec change approved",
    failure: "Could not approve the spec change",
  });
  const reject = useTaskWrite(id, {
    run: () => taskPost("/v1/operator/tasks/{id}/spec-change/reject", id, body()),
    success: "Spec change rejected",
    failure: "Could not reject the spec change",
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={(o) => !o && onClose()}
      title="Review spec change"
      side="sheet"
      submitLabel="Approve spec change"
      secondary={{
        label: "Reject",
        onSelect: () => reject.mutate(undefined, { onSuccess: onClose }),
      }}
      pending={approve.isPending || reject.isPending}
      disabled={!change}
      onSubmit={() => approve.mutate(undefined, { onSuccess: onClose })}
    >
      <p className="text-meta text-muted">{PEER}</p>
      {change ? <Markdown text={change.reason} /> : null}
      <h3 className="text-label text-muted uppercase">Proposed specs</h3>
      <SpecList specs={change?.proposed ?? []} />
      <h3 className="text-label text-muted uppercase">Approved now</h3>
      <SpecList specs={change?.current ?? []} />
      <TextAreaField label="Note to the agent (optional)" value={note} onChange={setNote} />
    </ActionDialog>
  );
}

export function Answer({ id, open, onClose, d }: ModalProps & { d: TaskDetail }) {
  const t = d.task;
  const [choice, setChoice] = useState(t.options[0] ?? "");
  const [text, setText] = useState("");
  const [note, setNote] = useState("");
  const answer = t.options.length > 0 ? choice : text;
  const write = useTaskWrite(id, {
    run: () =>
      taskPost("/v1/operator/tasks/{id}/answer", id, {
        revision: t.question_revision,
        answer,
        note: note.trim() === "" ? null : note,
      }),
    success: "Answer sent",
    failure: "Could not answer",
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={(o) => !o && onClose()}
      title="Answer"
      submitLabel="Answer"
      pending={write.isPending}
      disabled={answer.trim() === ""}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      <p className="text-meta text-muted">{PEER}</p>
      <Markdown text={t.ask ?? ""} />
      {t.options.length > 0 ? (
        <ChoiceField
          label="Your answer"
          value={choice}
          onChange={setChoice}
          options={t.options.map((o) => ({ value: o, label: o }))}
        />
      ) : (
        <TextAreaField label="Your answer" value={text} onChange={setText} required />
      )}
      <TextAreaField label="Note (optional)" value={note} onChange={setNote} />
    </ActionDialog>
  );
}
