import { describe, expect, it } from "vitest";
import { canDismiss, cardActions, releaseWords } from "./need-actions";
import { need } from "./fixtures";

const labels = (n: Parameters<typeof cardActions>[0]) => cardActions(n).map((a) => a.label);

describe("cardActions", () => {
  it("leads a plan with Approve plan, its paths required, and ends with Open", () => {
    const acts = cardActions(need({ quick_replies: ["A", "B"] }));
    expect(acts.map((a) => a.label)).toEqual(["Approve plan", "Request changes", "Open the page"]);
    expect(acts[0]?.ask).toMatchObject({
      kind: "sheet",
      choices: ["A", "B"],
      choiceRequired: true,
    });
    expect(acts[1]?.ask).toMatchObject({ noteRequired: true });
    expect(labels(need({ plan_only: true }))[0]).toBe("Approve plan (stays in backlog)");
  });

  it("answers a structured question, and replies to a plain block", () => {
    const q = need({ need: "blocked", ask: "Which?", options: ["x", "y"], question_revision: 2 });
    expect(labels(q)).toEqual(["Answer", "Reply in the thread", "Open the page"]);
    expect(cardActions(q)[0]?.ask).toMatchObject({ choices: ["x", "y"], choiceRequired: true });
    expect(labels(need({ need: "blocked", plan_id: null }))).toEqual(["Reply", "Open the page"]);
  });

  it("offers only the actions valid now", () => {
    expect(labels(need({ need: "ready-to-merge" }))).toEqual(["Open"]);
    const merge = {
      state: "ready",
      task_id: "t1",
      fingerprint: "m",
      ready: 1,
      total: 1,
      risk: "low",
      approval_required: false,
      button: "Merge PR",
      holding: null,
      reasons: [],
      progress: null,
      request_id: null,
    } as unknown as NonNullable<Parameters<typeof cardActions>[0]["merge"]>;
    expect(cardActions(need({ need: "ready-to-merge", merge }))[0]?.ask?.kind).toBe("confirm");
    // A task has no brief to re-dispatch; a delegation does.
    const task = need({ need: "stalled", stall: { kind: "task", id: "t", can_redispatch: false } });
    expect(labels(task)).toEqual(["Release the task", "Open the page"]);
    const del = need({
      need: "stalled",
      stall: { kind: "delegation", id: "d", can_redispatch: true },
    });
    expect(labels(del)).toEqual(["Re-dispatch from the saved brief", "Mark lost", "Open the page"]);
    expect(labels(need({ need: "github-app", href: "https://github.com/x" }))).toEqual(["Open"]);
  });

  it("decides sources by their change id, with the auto update's own words", () => {
    expect(labels(need({ need: "source-install", change_id: "c" }))).toEqual([
      "Approve install",
      "Reject install",
      "Open the page",
    ]);
    expect(labels(need({ need: "source-auto-updated", change_id: "c" })).slice(0, 2)).toEqual([
      "Keep update",
      "Revert update",
    ]);
    expect(labels(need({ need: "plugin-commit", change_id: "c" }))[0]).toBe("Mark resolved");
    expect(labels(need({ need: "source-install" }))).toEqual(["Open"]);
  });

  it("lets a reply send a quick reply or a note, never nothing", () => {
    const plain = cardActions(need({ need: "reply", reply_to: "agent:a", message_id: "m" }));
    expect(plain.map((a) => a.label)).toEqual(["Reply", "Archive", "Open the page"]);
    expect(plain[0]?.ask).toMatchObject({ note: "Reply", noteRequired: true });
    const quick = cardActions(
      need({ need: "reply", reply_to: "agent:a", message_id: "m", quick_replies: ["Yes"] })
    );
    expect(quick[0]?.ask).toMatchObject({
      choices: ["Yes"],
      noteRequired: false,
      requireAny: true,
    });
  });

  it("offers Archive for any message, Reply only with somewhere to send it", () => {
    expect(labels(need({ need: "reply", reply_to: null, message_id: "m" }))).toEqual([
      "Archive",
      "Open the page",
    ]);
    expect(labels(need({ need: "reply", reply_to: null, message_id: null }))).toEqual(["Open"]);
  });

  it("shows a spec change in its sheets", () => {
    const change = {
      proposal: "sp",
      at: "",
      reason: "r",
      proposer_agent_id: null,
      proposed: [],
      current: [],
    };
    const acts = cardActions(need({ need: "spec-change", pending_spec_change: change }));
    expect(acts.slice(0, 2).map((a) => a.ask)).toMatchObject([{ show: "spec" }, { show: "spec" }]);
  });

  it("links a PR card's primary out of Axle", () => {
    const acts = cardActions(need({ need: "review-cap", pr_url: "https://gh/pr/1" }));
    expect(acts[0]).toMatchObject({ label: "Open the PR", external: true });
  });

  it("warns about unpushed work on Release, and keeps Dismiss off replies", () => {
    expect(releaseWords(need({ lost_work: "mac:/w" }))).toContain("mac:/w");
    expect(
      releaseWords(need({ stall: { kind: "delegation", id: "d", can_redispatch: true } }))
    ).toContain("marked lost");
    expect(canDismiss(need({ need: "reply" }))).toBe(false);
    expect(canDismiss(need())).toBe(true);
  });
});
