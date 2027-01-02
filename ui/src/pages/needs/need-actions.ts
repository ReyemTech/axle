import type { Need, NeedActionId } from "@/api/needs";

/** How an action asks before it runs. */
export type Ask =
  /** A sheet (a bottom sheet on a phone) with the card's text and, maybe, input. */
  | {
      kind: "sheet";
      /** Choices shown as a radio group (plan paths, answers, quick replies). */
      choices?: string[];
      /** A choice must be picked before it can be sent. */
      choiceRequired?: boolean;
      /** The text box's label; absent: no text box. */
      note?: string;
      noteRequired?: boolean;
      /** A choice or some text, either, is needed. */
      requireAny?: boolean;
      /** What the sheet shows above the input. */
      show?: "plan" | "question" | "preview" | "spec";
    }
  /** A ConfirmDialog, for what cannot be undone. */
  | { kind: "confirm"; words: string; danger?: boolean }
  /** Runs at once. */
  | { kind: "run" };

export interface CardAction {
  label: string;
  /** What it sends; absent for a link. */
  action?: NeedActionId;
  ask?: Ask;
  href?: string;
  /** The link leaves Axle (a pull request, GitHub). */
  external?: boolean;
}

const sheet = (a: Omit<Extract<Ask, { kind: "sheet" }>, "kind"> = {}): Ask => ({
  kind: "sheet",
  ...a,
});
const confirmAsk = (words: string, danger = false): Ask => ({ kind: "confirm", words, danger });
const run: Ask = { kind: "run" };

const RELEASE_WORDS =
  "Its agent loses the claim and the task reopens, so another agent can claim it.";

/** What Release says it does, with the unpushed-work warning when there is some. */
export function releaseWords(n: Need): string {
  if (n.stall?.kind === "delegation")
    return "The delegation is marked lost; its agent is not told.";
  return n.lost_work
    ? `${RELEASE_WORDS} Work not pushed yet stays at ${n.lost_work} and would be left behind.`
    : RELEASE_WORDS;
}

function release(n: Need): CardAction[] {
  return n.stall
    ? [
        {
          label: n.stall.kind === "delegation" ? "Mark lost" : "Release the task",
          action: "release",
          ask: confirmAsk(releaseWords(n), true),
        },
      ]
    : [];
}

function answerOrReply(n: Need): CardAction[] {
  if (n.ask && n.question_revision !== null && n.question_revision !== undefined) {
    const choices = n.options;
    return [
      {
        label: "Answer",
        action: "answer",
        ask: sheet({
          show: "question",
          choices,
          choiceRequired: choices.length > 0,
          note: choices.length > 0 ? "Note (optional)" : "Your answer",
          noteRequired: choices.length === 0,
        }),
      },
      {
        label: "Reply in the thread",
        action: "post",
        ask: sheet({ note: "Message", noteRequired: true, show: "preview" }),
      },
    ];
  }
  return n.reply_task_id || n.task_id
    ? [
        {
          label: "Reply",
          action: "post",
          ask: sheet({ note: "Message", noteRequired: true, show: "preview" }),
        },
      ]
    : [];
}

/** The pull request, when the card has one. */
const pr = (n: Need, label = "Open the PR"): CardAction[] =>
  n.pr_url ? [{ label, href: n.pr_url, external: true }] : [];

/**
 * The card's actions, only those valid now (The State-Driven Actions Rule): the first is the
 * primary, the one that clears the card. Open (the classic page) closes every list, unless it
 * already is the primary. Snooze and Dismiss are added by the card.
 */
export function cardActions(n: Need): CardAction[] {
  const list = kindActions(n);
  const open: CardAction = { label: list.length === 0 ? "Open" : "Open the page", href: n.href };
  return list.some((a) => a.href === n.href) ? list : [...list, open];
}

function kindActions(n: Need): CardAction[] {
  switch (n.need) {
    case "plan":
      return n.plan_id
        ? [
            {
              label: n.plan_only ? "Approve plan (stays in backlog)" : "Approve plan",
              action: "approve-plan",
              ask: sheet({
                show: "plan",
                choices: n.quick_replies,
                choiceRequired: n.quick_replies.length > 0,
                note: "Note to the agent (optional)",
              }),
            },
            {
              label: "Request changes",
              action: "plan-changes",
              ask: sheet({ show: "plan", note: "What to change", noteRequired: true }),
            },
          ]
        : [];
    case "spec-change":
      return n.pending_spec_change
        ? [
            {
              label: "Approve spec change",
              action: "spec-approve",
              ask: sheet({ show: "spec", note: "Note (optional)" }),
            },
            {
              label: "Reject spec change",
              action: "spec-reject",
              ask: sheet({ show: "spec", note: "Why (optional)" }),
            },
          ]
        : [];
    case "request":
      return n.request_version === null || n.request_version === undefined
        ? []
        : [
            {
              label: "Approve request",
              action: "request-approve",
              ask: sheet({ show: "preview" }),
            },
            {
              label: "Decline request",
              action: "request-decline",
              ask: sheet({ show: "preview", note: "Note to the requester (optional)" }),
            },
            {
              label: "Reply to requester",
              action: "request-reply",
              ask: sheet({ show: "preview", note: "Message", noteRequired: true }),
            },
          ];
    case "blocked":
    case "no-progress":
      return answerOrReply(n);
    case "keeps-releasing":
      return [{ label: "Start again", action: "start", ask: run }, ...answerOrReply(n)];
    case "reply":
      // Reply needs where a reply goes; Archive only the message.
      return [
        ...(n.reply_to
          ? [
              {
                label: "Reply",
                action: "reply" as const,
                ask: sheet({
                  show: "preview",
                  choices: n.quick_replies,
                  note: n.quick_replies.length > 0 ? "Add a note (optional)" : "Reply",
                  noteRequired: n.quick_replies.length === 0,
                  requireAny: true,
                }),
              },
            ]
          : []),
        ...(n.message_id ? [{ label: "Archive", action: "archive" as const, ask: run }] : []),
      ];
    case "ready-to-merge":
      return n.merge?.state === "ready"
        ? [
            {
              label: n.merge.button,
              action: "merge",
              ask: confirmAsk(
                n.merge.approval_required
                  ? `${n.merge.button}, approving its high-risk changes. Merged PRs cannot be unmerged here.`
                  : `${n.merge.button} now. Merged PRs cannot be unmerged here.`
              ),
            },
          ]
        : [];
    case "source-install":
      return n.change_id
        ? [
            {
              label: "Approve install",
              action: "install-approve",
              ask: sheet({ show: "preview" }),
            },
            {
              label: "Reject install",
              action: "install-reject",
              ask: confirmAsk(
                "The plugin is not installed; its source asks again at its next commit.",
                true
              ),
            },
          ]
        : [];
    case "plugin-commit":
      return n.change_id ? [{ label: "Mark resolved", action: "install-reject", ask: run }] : [];
    case "source-update":
    case "source-auto-updated": {
      if (!n.change_id) return [];
      const auto = n.need === "source-auto-updated";
      return [
        {
          label: auto ? "Keep update" : "Approve update",
          action: "update-approve",
          ask: sheet({ show: "preview" }),
        },
        {
          label: auto ? "Revert update" : "Reject update",
          action: "update-reject",
          ask: confirmAsk(
            auto
              ? "The source goes back to the reviewed commit."
              : "The served commit stays; this update is not taken.",
            true
          ),
        },
      ];
    }
    case "stalled":
      return [
        ...(n.stall?.can_redispatch
          ? [{ label: "Re-dispatch from the saved brief", action: "redispatch" as const, ask: run }]
          : []),
        ...release(n),
      ];
    case "stale-holder":
      return [...release(n), ...pr(n)];
    case "pr-conflict":
      return [...pr(n), ...release(n)];
    case "ci-failing":
    case "pr-closed":
    case "merged-elsewhere":
      return [{ label: "Open the task", href: n.href }, ...release(n)];
    case "waiting-on-agents":
      return n.autonomy_project ? [{ label: "Wake now", action: "wake-now", ask: run }] : [];
    case "review-cap":
    case "review-round":
    case "repeated-dequeue":
      return pr(n);
    case "pr-overlap":
      return pr(n, "Open the first PR");
    default:
      return [];
  }
}

/** Whether the card offers Dismiss (a reply's is Archive). */
export const canDismiss = (n: Need) => n.need !== "reply";
