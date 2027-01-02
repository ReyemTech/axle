import { afterEach, describe, expect, it, vi } from "vitest";
import { need } from "@/pages/needs/fixtures";
import { json } from "@/test/render";
import { api } from "./client";
import { replyBody, runNeedAction, type NeedActionId } from "./needs";

const merge = {
  state: "ready",
  task_id: "m1",
  fingerprint: "fp",
  approval_required: true,
} as unknown as NonNullable<ReturnType<typeof need>["merge"]>;

const card = need({
  task_id: "t1",
  plan_id: "p1",
  request_version: 4,
  question_revision: 2,
  reply_task_id: "r1",
  reply_to: "agent:a1",
  reply_subject: "Re: hi",
  message_id: "m9",
  merge,
  change_id: "c1",
  stall: { kind: "delegation", id: "d1", can_redispatch: true },
  autonomy_project: "pr1",
  pending_spec_change: {
    proposal: "sp1",
    at: "",
    reason: "",
    proposer_agent_id: null,
    proposed: [],
    current: [],
  },
});

// Each action: the route it posts to, its path params and the body it sends.
const cases: [NeedActionId, string, Record<string, string>, unknown][] = [
  [
    "approve-plan",
    "/v1/operator/tasks/{id}/plan/approve",
    { id: "t1" },
    { plan: "p1", option: "A", note: "ok" },
  ],
  [
    "plan-changes",
    "/v1/operator/tasks/{id}/plan/changes",
    { id: "t1" },
    { plan: "p1", note: "ok" },
  ],
  [
    "spec-approve",
    "/v1/operator/tasks/{id}/spec-change/approve",
    { id: "t1" },
    { proposal: "sp1", note: "ok" },
  ],
  [
    "spec-reject",
    "/v1/operator/tasks/{id}/spec-change/reject",
    { id: "t1" },
    { proposal: "sp1", note: "ok" },
  ],
  [
    "request-approve",
    "/v1/operator/tasks/{id}/request/approve",
    { id: "t1" },
    { version: 4, note: "ok" },
  ],
  [
    "request-decline",
    "/v1/operator/tasks/{id}/request/decline",
    { id: "t1" },
    { version: 4, note: "ok" },
  ],
  [
    "request-reply",
    "/v1/operator/tasks/{id}/request/reply",
    { id: "t1" },
    { version: 4, body: "ok" },
  ],
  [
    "answer",
    "/v1/operator/tasks/{id}/answer",
    { id: "r1" },
    { revision: 2, answer: "A", note: "ok" },
  ],
  [
    "post",
    "/v1/operator/tasks/{id}/post",
    { id: "r1" },
    { body: "ok", subject: null, importance: null },
  ],
  ["start", "/v1/operator/tasks/{id}/start", { id: "r1" }, {}],
  [
    "reply",
    "/v1/operator/messages",
    {},
    { to: "agent:a1", body: "A\n\nok", subject: "Re: hi", reply_to: "m9", importance: null },
  ],
  ["archive", "/v1/operator/inbox/{id}/archive", { id: "m9" }, {}],
  ["install-approve", "/v1/operator/sources/pending/{id}/approve", { id: "c1" }, {}],
  ["install-reject", "/v1/operator/sources/pending/{id}/reject", { id: "c1" }, {}],
  ["update-approve", "/v1/operator/sources/updates/{id}/approve", { id: "c1" }, {}],
  ["update-reject", "/v1/operator/sources/updates/{id}/reject", { id: "c1" }, {}],
  [
    "redispatch",
    "/v1/operator/stalls/{kind}/{id}/redispatch",
    { kind: "delegation", id: "d1" },
    {},
  ],
  ["release", "/v1/operator/stalls/{kind}/{id}/release", { kind: "delegation", id: "d1" }, {}],
  ["wake-now", "/v1/operator/projects/{id}/autonomy/wake-now", { id: "pr1" }, {}],
];

afterEach(() => vi.restoreAllMocks());

describe("runNeedAction", () => {
  it.each(cases)("%s posts to its route", async (action, path, params, body) => {
    const post = vi
      .spyOn(api, "POST")
      .mockResolvedValue({ data: { ok: true }, response: json({}) });
    await runNeedAction({ need: card, action, choice: "A", note: " ok ", label: action });
    const [sentPath, init] = post.mock.calls[0] as unknown as [
      string,
      { params?: { path: unknown }; body: unknown },
    ];
    expect(sentPath).toBe(path);
    if (Object.keys(params).length > 0) expect(init.params?.path).toEqual(params);
    expect(init.body).toEqual(body);
  });

  it("merges with the fingerprint it read and a fresh request id", async () => {
    const post = vi
      .spyOn(api, "POST")
      .mockResolvedValue({ data: { ok: true }, response: json({}) });
    await runNeedAction({ need: card, action: "merge", label: "Merge" });
    const [path, init] = post.mock.calls[0] as unknown as [
      string,
      { body: Record<string, unknown> },
    ];
    expect(path).toBe("/v1/operator/tasks/{id}/merge");
    expect(init.body).toMatchObject({ fingerprint: "fp", approve_high_risk: true });
    expect(typeof init.body.request_id).toBe("string");
  });

  it("sends a text answer as the answer, and leaves empty notes out", async () => {
    const post = vi
      .spyOn(api, "POST")
      .mockResolvedValue({ data: { ok: true }, response: json({}) });
    await runNeedAction({ need: card, action: "answer", note: "Postgres", label: "Answer" });
    await runNeedAction({ need: card, action: "approve-plan", note: "  ", label: "Approve" });
    expect(post.mock.calls[0]?.[1]).toMatchObject({ body: { answer: "Postgres", note: null } });
    expect(post.mock.calls[1]?.[1]).toMatchObject({ body: { option: null, note: null } });
  });

  it("refuses a card that lacks what its action names", async () => {
    const bare = need({ task_id: null, plan_id: null, change_id: null });
    const none: NeedActionId[] = [
      "approve-plan",
      "request-approve",
      "request-reply",
      "answer",
      "merge",
      "install-approve",
      "release",
      "wake-now",
    ];
    for (const action of none)
      await expect(runNeedAction({ need: bare, action, label: action })).rejects.toThrow(/no /);
  });

  it("acts on a card about no task by its own ids", async () => {
    const post = vi
      .spyOn(api, "POST")
      .mockResolvedValue({ data: { ok: true }, response: json({}) });
    const source = need({ task_id: null, change_id: "c2" });
    await runNeedAction({ need: source, action: "install-approve", label: "Approve install" });
    expect(post.mock.calls[0]?.[1]).toMatchObject({ params: { path: { id: "c2" } } });
  });

  it("puts a quick reply before the note", () => {
    expect(replyBody("Yes", "  ")).toBe("Yes");
    expect(replyBody(undefined, "note")).toBe("note");
  });
});
