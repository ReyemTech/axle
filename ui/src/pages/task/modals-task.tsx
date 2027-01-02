// The task's own changes: its details, links, holder and lifecycle.
import { useState } from "react";
import { removeRelated, sendMessage, taskPost } from "@/api/task";
import { useProjects } from "@/api/usage";
import { ActionDialog } from "@/components/patterns/action-dialog";
import { ConfirmDialog } from "@/components/patterns/confirm-dialog";
import { ChoiceField, TextAreaField, TextField } from "@/components/patterns/fields";
import { InlineButton } from "@/components/patterns/inline-button";
import { ProjectPicker } from "@/components/patterns/project-picker";
import type { TaskDetail } from "./state";
import { useTaskWrite, type ModalProps } from "./write";

const PRIORITIES = ["low", "normal", "high", "urgent"];
const SIZES = ["XS", "S", "M", "L", "XL"];
const LINK_KINDS = [
  { value: "relates", label: "Relates to" },
  { value: "blocked-by", label: "Blocked by" },
  { value: "blocks", label: "Blocks" },
  { value: "follow-up", label: "Follow-up of" },
  { value: "duplicate", label: "Duplicate of" },
];

const closeOn = (onClose: () => void) => (o: boolean) => {
  if (!o) onClose();
};

export function Details({ id, open, onClose, d }: ModalProps & { d: TaskDetail }) {
  const t = d.task;
  const projects = useProjects();
  const [priority, setPriority] = useState(t.priority);
  const [size, setSize] = useState(t.size.toUpperCase());
  const [rationale, setRationale] = useState("");
  const [project, setProject] = useState<string | null>(null);
  const sizeChanged = size !== t.size.toUpperCase();
  const write = useTaskWrite<string>(id, {
    run: async () => {
      if (priority !== t.priority)
        await taskPost("/v1/operator/tasks/{id}/priority", id, { priority });
      if (sizeChanged)
        await taskPost("/v1/operator/tasks/{id}/estimate", id, {
          size,
          rationale,
          requirements: t.requirements,
        });
      if (project) await taskPost("/v1/operator/tasks/{id}/projects", id, { project });
    },
    success: "Details saved",
    failure: "Could not save the details",
    // The priority is the one change with a way back.
    undo: (before) => taskPost("/v1/operator/tasks/{id}/priority", id, { priority: before }),
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title="Details"
      submitLabel="Save details"
      pending={write.isPending}
      disabled={
        (sizeChanged && rationale.trim() === "") ||
        (!sizeChanged && priority === t.priority && !project)
      }
      onSubmit={() => write.mutate(t.priority, { onSuccess: onClose })}
    >
      <ChoiceField
        label="Priority"
        value={priority}
        onChange={setPriority}
        options={PRIORITIES.map((p) => ({ value: p, label: p }))}
      />
      <ChoiceField
        label="Size"
        value={size}
        onChange={setSize}
        options={SIZES.map((s) => ({ value: s, label: s }))}
      />
      {sizeChanged ? (
        <TextAreaField label="Why this size" value={rationale} onChange={setRationale} required />
      ) : null}
      <ProjectPicker
        label="Add a project"
        projects={(projects.data?.projects ?? [])
          .filter((p) => p.id !== t.project_id && !d.projects.includes(p.id))
          .map((p) => ({ key: p.key, name: p.display_name }))}
        value={project}
        onChange={setProject}
      />
    </ActionDialog>
  );
}

export function Links({ id, open, onClose, d }: ModalProps & { d: TaskDetail }) {
  const [kind, setKind] = useState("relates");
  const [other, setOther] = useState("");
  const [parent, setParent] = useState("");
  const write = useTaskWrite(id, {
    run: async () => {
      if (other.trim())
        await taskPost("/v1/operator/tasks/{id}/related", id, { task: other, kind });
      if (parent.trim()) await taskPost("/v1/operator/tasks/{id}/parent", id, { parent });
    },
    success: "Links saved",
    failure: "Could not save the links",
  });
  const unlink = useTaskWrite<string>(id, {
    run: (o) => removeRelated(id, o),
    success: "Link removed",
    failure: "Could not remove the link",
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title="Links and parent"
      submitLabel="Save links"
      pending={write.isPending}
      disabled={other.trim() === "" && parent.trim() === ""}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      {d.related.length > 0 ? (
        <ul className="flex flex-col gap-xs">
          {d.related.map((r) => (
            <li key={`${r.task_id}-${r.kind}`} className="flex items-center justify-between gap-sm">
              <span className="text-body">
                {r.label}{" "}
                <a className="text-accent-text underline" href={`/ui/tasks/${r.task_id}`}>
                  {r.title}
                </a>
              </span>
              {r.outgoing ? (
                <InlineButton onClick={() => unlink.mutate(r.task_id)} disabled={unlink.isPending}>
                  Remove
                </InlineButton>
              ) : null}
            </li>
          ))}
        </ul>
      ) : (
        <p className="text-meta text-muted">No links yet.</p>
      )}
      <ChoiceField label="Kind of link" value={kind} onChange={setKind} options={LINK_KINDS} />
      <TextField label="Other task (id or link)" value={other} onChange={setOther} />
      <TextField
        label="Parent task (id or link)"
        value={parent}
        onChange={setParent}
        {...(d.task.parent_id ? { hint: `Now: ${d.task.parent_id.slice(0, 8)}` } : {})}
      />
    </ActionDialog>
  );
}

/** A confirm-then-do modal for a write with no input. */
function Confirmed({
  id,
  open,
  onClose,
  title,
  body,
  verb,
  path,
  success,
  danger = false,
}: ModalProps & {
  title: string;
  body: string;
  verb: string;
  path: Parameters<typeof taskPost>[0];
  success: string;
  danger?: boolean;
}) {
  const write = useTaskWrite(id, {
    run: () => taskPost(path, id),
    success,
    failure: `Could not ${verb.toLowerCase()}`,
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title={title}
      submitLabel={verb}
      danger={danger}
      pending={write.isPending}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      <p className="text-body">{body}</p>
    </ActionDialog>
  );
}

export function ForceRelease(p: ModalProps) {
  return (
    <Confirmed
      {...p}
      title="Force release"
      body="The holder loses its claim and the task goes back to open, for any agent to take. Its work so far stays in the thread."
      verb="Force release"
      path="/v1/operator/tasks/{id}/reopen"
      success="Released: the task is open"
      danger
    />
  );
}

export function MoveToBacklog(p: ModalProps) {
  return (
    <Confirmed
      {...p}
      title="Move to backlog"
      body="No agent starts it, is offered it or is woken for it until you press Start. Its open subtasks move with it."
      verb="Move to backlog"
      path="/v1/operator/tasks/{id}/backlog"
      success="Moved to the backlog"
    />
  );
}

export function Handoff(p: ModalProps & { d: TaskDetail }) {
  const write = useTaskWrite(p.id, {
    run: () =>
      taskPost("/v1/operator/tasks/{id}/handoff", p.id, { session: p.d.task.owner_session_id }),
    success: "Handoff asked for",
    failure: "Could not ask for a handoff",
  });
  return (
    <ActionDialog
      open={p.open}
      onOpenChange={closeOn(p.onClose)}
      title="Hand off session"
      submitLabel="Hand off session"
      pending={write.isPending}
      onSubmit={() => write.mutate(undefined, { onSuccess: p.onClose })}
    >
      <p className="text-body">
        The holder's session writes a handoff and a fresh session carries on from it. The task keeps
        its claim.
      </p>
    </ActionDialog>
  );
}

export function Message({
  id,
  open,
  onClose,
  d,
  agent,
}: ModalProps & { d: TaskDetail; agent: string }) {
  const [body, setBody] = useState("");
  const write = useTaskWrite(id, {
    run: () => sendMessage(`agent:${d.task.owner_agent_id ?? ""}`, body),
    success: "Message sent",
    failure: "Could not send the message",
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title="Message this agent"
      description={`To ${agent}.`}
      submitLabel="Send message"
      pending={write.isPending}
      disabled={body.trim() === ""}
      onSubmit={() =>
        write.mutate(undefined, {
          onSuccess: () => {
            setBody("");
            onClose();
          },
        })
      }
    >
      <TextAreaField label="Message" value={body} onChange={setBody} required />
    </ActionDialog>
  );
}

export function DeclineRequest({ id, open, onClose, d }: ModalProps & { d: TaskDetail }) {
  const [note, setNote] = useState("");
  const write = useTaskWrite(id, {
    run: () =>
      taskPost("/v1/operator/tasks/{id}/request/decline", id, { version: d.task.version, note }),
    success: "Request declined",
    failure: "Could not decline the request",
  });
  return (
    <ActionDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title="Decline request"
      submitLabel="Decline request"
      danger
      pending={write.isPending}
      disabled={note.trim() === ""}
      onSubmit={() => write.mutate(undefined, { onSuccess: onClose })}
    >
      <TextAreaField
        label="Why (the requester reads it)"
        value={note}
        onChange={setNote}
        required
      />
    </ActionDialog>
  );
}

export function CancelTask({ id, open, onClose }: ModalProps) {
  const write = useTaskWrite(id, {
    run: () => taskPost("/v1/operator/tasks/{id}/cancel", id),
    success: "Task cancelled",
    failure: "Could not cancel the task",
  });
  return (
    <ConfirmDialog
      open={open}
      onOpenChange={closeOn(onClose)}
      title="Cancel task"
      description="The task ends without being done: its holder is released, no agent takes it again, and tasks blocked by it are freed. It cannot be undone."
      confirmLabel="Cancel task"
      danger
      onConfirm={() => write.mutate(undefined)}
    />
  );
}
