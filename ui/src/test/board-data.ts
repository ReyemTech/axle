// Board and Queue fixtures for the tests.
import type { BoardCard, BoardColumn } from "@/api/board";

export function task(id: string, status = "open", extra: object = {}) {
  return {
    id,
    title: `Task ${id}`,
    status,
    priority: "normal",
    plan_state: "none",
    project_id: "p1",
    body: "",
    created_at: "2027-01-01T00:00:00Z",
    updated_at: "2027-01-01T00:00:00Z",
    options: [],
    requirements: [],
    requires_plan: false,
    plan_only: false,
    size: "M",
    version: 1,
    ...extra,
  };
}

export function card(id: string, status = "open", extra: Partial<BoardCard> = {}): BoardCard {
  return {
    task: task(id, status),
    urgent: false,
    blocked_by: [],
    waiting_for: false,
    in_pr: false,
    ...extra,
  };
}

export function column(status: string, cards: BoardCard[], extra: Partial<BoardColumn> = {}) {
  return {
    status,
    label: status.charAt(0).toUpperCase() + status.slice(1),
    cards,
    requested: [],
    gated: [],
    ...extra,
  };
}
