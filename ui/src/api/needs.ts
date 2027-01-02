// Needs you's writes: every card action, snooze, dismiss and restore, each the operator route
// the classic card's form posts to (docs/superpowers/specs/2027-01-02-needs-you-brief.md).
import type { components } from "./schema";
import { api, unwrap } from "./client";
import { queryKeys } from "./queryKeys";
import { useMutationToast } from "./useMutationToast";

export type Need = components["schemas"]["NeedView"];
export type HiddenNeed = components["schemas"]["HiddenNeedView"];

/** What a card's action does, by id (see `pages/needs/need-actions.ts`). */
export type NeedActionId =
  | "approve-plan"
  | "plan-changes"
  | "spec-approve"
  | "spec-reject"
  | "request-approve"
  | "request-decline"
  | "request-reply"
  | "answer"
  | "post"
  | "start"
  | "reply"
  | "archive"
  | "merge"
  | "install-approve"
  | "install-reject"
  | "update-approve"
  | "update-reject"
  | "redispatch"
  | "release"
  | "wake-now";

export interface NeedActionInput {
  need: Need;
  action: NeedActionId;
  /** The chosen option (a plan path, an answer, a quick reply), when the sheet offered some. */
  choice?: string | undefined;
  /** What the owner typed in the sheet. */
  note?: string | undefined;
  /** The action's words, for its toast ("Approve plan"). */
  label: string;
}

const need = (v: string | null | undefined, what: string): string => {
  if (!v) throw new Error(`This card has no ${what}.`);
  return v;
};

const optional = (s: string | undefined) => (s?.trim() ? s.trim() : undefined);

/** A reply's body: the quick reply first, then the note, as the classic form sends it. */
export function replyBody(choice?: string, note?: string): string {
  return [optional(choice), optional(note)].filter(Boolean).join("\n\n");
}

/** Sends one card action to its operator route. */
export async function runNeedAction({ need: n, action, choice, note }: NeedActionInput) {
  const task = () => ({ params: { path: { id: need(n.task_id, "task") } } });
  const post = (id: string, body: string) =>
    api.POST("/v1/operator/tasks/{id}/post", {
      params: { path: { id } },
      body: { body, subject: null, importance: null },
    });
  switch (action) {
    case "approve-plan":
      return unwrap(
        await api.POST("/v1/operator/tasks/{id}/plan/approve", {
          ...task(),
          body: {
            plan: need(n.plan_id, "plan"),
            option: optional(choice) ?? null,
            note: optional(note) ?? null,
          },
        })
      );
    case "plan-changes":
      return unwrap(
        await api.POST("/v1/operator/tasks/{id}/plan/changes", {
          ...task(),
          body: { plan: need(n.plan_id, "plan"), note: note?.trim() ?? "" },
        })
      );
    case "spec-approve":
    case "spec-reject": {
      const proposal = need(n.pending_spec_change?.proposal, "spec change");
      const body = { proposal, note: optional(note) ?? null };
      return unwrap(
        action === "spec-approve"
          ? await api.POST("/v1/operator/tasks/{id}/spec-change/approve", { ...task(), body })
          : await api.POST("/v1/operator/tasks/{id}/spec-change/reject", { ...task(), body })
      );
    }
    case "request-approve":
    case "request-decline": {
      const version = n.request_version;
      if (version === null || version === undefined) throw new Error("This card has no request.");
      const body = { version, note: optional(note) ?? null };
      return unwrap(
        action === "request-approve"
          ? await api.POST("/v1/operator/tasks/{id}/request/approve", { ...task(), body })
          : await api.POST("/v1/operator/tasks/{id}/request/decline", { ...task(), body })
      );
    }
    case "request-reply": {
      const version = n.request_version;
      if (version === null || version === undefined) throw new Error("This card has no request.");
      return unwrap(
        await api.POST("/v1/operator/tasks/{id}/request/reply", {
          ...task(),
          body: { version, body: note?.trim() ?? "" },
        })
      );
    }
    case "answer": {
      const revision = n.question_revision;
      if (revision === null || revision === undefined)
        throw new Error("This card has no question.");
      const answer = optional(choice) ?? note?.trim() ?? "";
      return unwrap(
        await api.POST("/v1/operator/tasks/{id}/answer", {
          params: { path: { id: need(n.reply_task_id ?? n.task_id, "task") } },
          body: { revision, answer, note: choice ? (optional(note) ?? null) : null },
        })
      );
    }
    case "post":
      return unwrap(await post(need(n.reply_task_id ?? n.task_id, "task"), note?.trim() ?? ""));
    case "start":
      return unwrap(
        await api.POST("/v1/operator/tasks/{id}/start", {
          params: { path: { id: need(n.reply_task_id ?? n.task_id, "task") } },
          body: {},
        })
      );
    case "reply":
      return unwrap(
        await api.POST("/v1/operator/messages", {
          body: {
            to: need(n.reply_to, "reply address"),
            body: replyBody(choice, note),
            subject: n.reply_subject ?? null,
            reply_to: n.message_id ?? null,
            importance: null,
          },
        })
      );
    case "archive":
      return unwrap(
        await api.POST("/v1/operator/inbox/{id}/archive", {
          params: { path: { id: need(n.message_id, "message") } },
          body: {},
        })
      );
    case "merge": {
      const m = n.merge;
      if (!m) throw new Error("This card has no stack to merge.");
      return unwrap(
        await api.POST("/v1/operator/tasks/{id}/merge", {
          params: { path: { id: m.task_id } },
          body: {
            request_id: crypto.randomUUID(),
            fingerprint: m.fingerprint,
            approve_high_risk: m.approval_required,
          },
        })
      );
    }
    case "install-approve":
    case "install-reject": {
      const params = { path: { id: need(n.change_id, "change") } };
      return unwrap(
        action === "install-approve"
          ? await api.POST("/v1/operator/sources/pending/{id}/approve", { params, body: {} })
          : await api.POST("/v1/operator/sources/pending/{id}/reject", { params, body: {} })
      );
    }
    case "update-approve":
    case "update-reject": {
      const params = { path: { id: need(n.change_id, "change") } };
      return unwrap(
        action === "update-approve"
          ? await api.POST("/v1/operator/sources/updates/{id}/approve", { params, body: {} })
          : await api.POST("/v1/operator/sources/updates/{id}/reject", { params, body: {} })
      );
    }
    case "redispatch":
    case "release": {
      const s = n.stall;
      if (!s) throw new Error("This card has no stalled work.");
      const params = { path: { kind: s.kind, id: s.id } };
      return unwrap(
        action === "redispatch"
          ? await api.POST("/v1/operator/stalls/{kind}/{id}/redispatch", { params, body: {} })
          : await api.POST("/v1/operator/stalls/{kind}/{id}/release", { params, body: {} })
      );
    }
    case "wake-now":
      return unwrap(
        await api.POST("/v1/operator/projects/{id}/autonomy/wake-now", {
          params: { path: { id: need(n.autonomy_project, "project") } },
          body: {},
        })
      );
  }
}

const touched = [queryKeys.needs(), queryKeys.stats(), queryKeys.tasks()];

/** One card action, with its toast in the action's words. */
export function useNeedAction() {
  return useMutationToast({
    run: runNeedAction,
    success: (_out: unknown, i: NeedActionInput) => `${i.label}: done`,
    failure: (i: NeedActionInput) => `Could not ${i.label.toLowerCase()}`,
    invalidates: touched,
  });
}

/** The snooze presets, as `needs/hide` names them. */
export const SNOOZES = [
  { value: "1h", label: "1 hour" },
  { value: "4h", label: "4 hours" },
  { value: "tomorrow", label: "tomorrow 09:00" },
  { value: "1w", label: "1 week" },
] as const;

export interface HideInput {
  need: Need;
  /** A snooze preset or `dismiss`. */
  for: string;
}

/** Snooze or Dismiss a card; only while it is as you saw it (else a 409). */
export function useHideNeed() {
  return useMutationToast({
    run: async ({ need: n, for: hideFor }: HideInput) =>
      unwrap(
        await api.POST("/v1/operator/needs/hide", {
          body: { key: n.key, fingerprint: n.fingerprint, for: hideFor },
        })
      ),
    success: (_out: unknown, i: HideInput) =>
      i.for === "dismiss" ? "Card dismissed" : "Card snoozed",
    failure: (i: HideInput) =>
      i.for === "dismiss" ? "Could not dismiss the card" : "Could not snooze the card",
    invalidates: touched,
  });
}

/** Restore a snoozed or dismissed card. */
export function useUnhideNeed() {
  return useMutationToast({
    run: async (key: string) =>
      unwrap(await api.POST("/v1/operator/needs/unhide", { body: { key } })),
    success: "Card restored",
    failure: "Could not restore the card",
    invalidates: touched,
  });
}
