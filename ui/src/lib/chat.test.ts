import { describe, expect, it } from "vitest";
import type { ChatEntry, ChatPeer } from "@/api/chat";
import { openOptions, peerName, peerState, receiptText } from "./chat";

const peer: ChatPeer = {
  id: "a1",
  project_id: "p1",
  host: "mac",
  harness: "claude-code",
  state: "idle",
  queues: false,
  task: null,
  last_seen: null,
};

const entry = (over: Partial<ChatEntry>): ChatEntry => ({
  id: "m",
  direction: "from_agent",
  subject: null,
  body: "",
  html: "",
  options: [],
  task: null,
  answers: null,
  settled: null,
  receipt: null,
  unread: false,
  created_at: "2027-01-02T10:00:00Z",
  ...over,
});

describe("chat words", () => {
  it("names the agent by project, host and harness", () => {
    const projects = [{ id: "p1", key: "github.com/acme/api", display_name: "api" }];
    expect(peerName(peer, projects)).toBe("acme › api · mac · claude-code");
    expect(peerName({ ...peer, project_id: null }, projects)).toBe("mac · claude-code");
  });

  it("words every state, and an unknown one as it came", () => {
    expect(peerState("waiting_on_you")).toEqual({ word: "waiting on you", aspect: "amber" });
    expect(peerState("working").word).toBe("working");
    expect(peerState("new_state")).toEqual({ word: "new state", aspect: "neutral" });
    expect(peerState("").word).toBe("unknown");
  });

  it("says queued while the agent cannot read at once", () => {
    expect(receiptText("sent", true)).toBe("queued, delivered at its next step");
    expect(receiptText("sent", false)).toBe("sent");
    expect(receiptText("read", true)).toBe("read");
  });

  it("keeps quick replies until you write after them or they are settled", () => {
    const ask = entry({ id: "q", options: ["Yes", "No"] });
    expect(openOptions([ask], 0)).toEqual(["Yes", "No"]);
    expect(openOptions([ask, entry({ id: "r", direction: "to_agent" })], 0)).toEqual([]);
    expect(openOptions([{ ...ask, settled: "answered itself" }], 0)).toEqual([]);
    expect(openOptions([entry({ direction: "to_agent", options: ["x"] })], 0)).toEqual([]);
    expect(openOptions([], 3)).toEqual([]);
  });
});
