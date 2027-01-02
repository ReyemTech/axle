import { expect, it } from "vitest";
import { conversationLog, type ChatEntry } from "./chat";

const m = (id: string, at: string) => ({ id, created_at: at }) as ChatEntry;

it("joins the pages oldest first, each message once", () => {
  const newest = { messages: [m("b", "2027-01-02T10:01:00Z"), m("c", "2027-01-02T10:02:00Z")] };
  const older = { messages: [m("a", "2027-01-02T10:00:00Z"), m("b", "2027-01-02T10:01:00Z")] };
  expect(conversationLog([newest, older]).map((x) => x.id)).toEqual(["a", "b", "c"]);
  expect(conversationLog([])).toEqual([]);
});
