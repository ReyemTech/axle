import { fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { DataTable, type Column } from "./data-table";

interface Row {
  id: string;
  n: number;
}
const columns: Column<Row>[] = [
  { key: "id", header: "Task", cell: (r) => r.id },
  { key: "n", header: "Count", cell: (r) => r.n, numeric: true },
];

const renderOne = () =>
  render(
    <DataTable
      caption="Tasks"
      columns={columns}
      rows={[{ id: "axl-1", n: 3 }]}
      rowKey={(r) => r.id}
      empty="None"
    />
  );

describe("DataTable", () => {
  it("renders a header and a row per item, numbers aligned right", () => {
    renderOne();
    const table = screen.getByRole("table", { name: "Tasks" });
    expect(within(table).getByRole("columnheader", { name: "Count" })).toHaveClass("text-right");
    expect(within(table).getByRole("cell", { name: "3" })).toHaveClass("tabular-nums");
    expect(within(table).getAllByRole("row")).toHaveLength(2);
  });

  it("also lays the rows out as cards for a narrow container", () => {
    renderOne();
    const cards = screen.getByRole("list", { name: "Tasks" });
    expect(cards).toHaveClass("@min-[40rem]:hidden");
    const card = within(cards).getByRole("listitem");
    expect(card).toHaveTextContent("axl-1");
    expect(within(card).getByText("Count").tagName).toBe("DT");
    expect(within(card).getByText("3")).toHaveClass("tabular-nums");
  });

  it("says so when empty", () => {
    render(<DataTable columns={columns} rows={[]} rowKey={(r) => r.id} empty="No tasks yet" />);
    expect(screen.getByRole("heading", { name: "No tasks yet" })).toBeInTheDocument();
    expect(screen.queryByRole("table")).toBeNull();
  });

  it("says so while loading", () => {
    render(<DataTable columns={columns} rows={[]} rowKey={(r) => r.id} empty="x" loading />);
    expect(screen.getByRole("status")).toHaveTextContent("Loading…");
  });

  it("sorts by a header button, and the second click reverses", async () => {
    const u = userEvent.setup();
    const sortable: Column<Row>[] = [
      { key: "id", header: "Task", cell: (r) => r.id },
      { key: "n", header: "Count", cell: (r) => r.n, numeric: true, sort: (a, b) => a.n - b.n },
    ];
    render(
      <DataTable
        caption="Tasks"
        columns={sortable}
        rows={[
          { id: "b", n: 2 },
          { id: "a", n: 1 },
        ]}
        rowKey={(r) => r.id}
        empty="None"
      />
    );
    const table = screen.getByRole("table", { name: "Tasks" });
    const first = () => within(table).getAllByRole("row")[1];
    expect(first()).toHaveTextContent("b");
    const head = within(table).getByRole("columnheader", { name: /Count/ });
    expect(head).toHaveAttribute("aria-sort", "none");
    await u.click(within(head).getByRole("button"));
    expect(head).toHaveAttribute("aria-sort", "ascending");
    expect(first()).toHaveTextContent("a");
    await u.click(within(head).getByRole("button"));
    expect(head).toHaveAttribute("aria-sort", "descending");
    expect(first()).toHaveTextContent("b");
  });

  it("filters, ticks rows and all shown, and enters Select mode on a long press", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const u = userEvent.setup({ advanceTimers: (ms) => vi.advanceTimersByTime(ms) });
    const seen: string[][] = [];
    function Picker() {
      const [selected, setSelected] = useState<ReadonlySet<string>>(new Set());
      const [mode, setMode] = useState(false);
      return (
        <DataTable
          caption="Tasks"
          columns={columns}
          rows={[
            { id: "axl-1", n: 1 },
            { id: "axl-2", n: 2 },
            { id: "axl-3", n: 3 },
          ]}
          rowKey={(r) => r.id}
          empty="None"
          filter={(r) => r.id}
          selection={{
            selected,
            onChange: (next) => {
              seen.push([...next]);
              setSelected(next);
            },
            label: (r) => `Select: ${r.id}`,
            canSelect: (r) => r.n !== 3,
            mode,
            onMode: setMode,
          }}
        />
      );
    }
    render(<Picker />);
    const table = screen.getByRole("table", { name: "Tasks" });
    expect(within(table).queryByRole("checkbox", { name: "Select: axl-3" })).toBeNull();
    await u.click(within(table).getByRole("checkbox", { name: "Select: axl-1" }));
    expect(seen.at(-1)).toEqual(["axl-1"]);
    const all = within(table).getByRole("checkbox", { name: "Select all shown" });
    await u.click(all);
    expect(seen.at(-1)).toEqual(["axl-1", "axl-2"]);
    await u.click(all);
    expect(seen.at(-1)).toEqual([]);
    await u.click(within(table).getByRole("checkbox", { name: "Select: axl-2" }));
    await u.click(within(table).getByRole("checkbox", { name: "Select: axl-2" }));
    expect(seen.at(-1)).toEqual([]);

    // The cards show no checkbox until a long press (a short one does nothing).
    const cards = screen.getByRole("list", { name: "Tasks" });
    expect(within(cards).queryByRole("checkbox")).toBeNull();
    const [card] = within(cards).getAllByRole("listitem");
    if (!card) throw new Error("no card");
    fireEvent.pointerDown(card);
    fireEvent.pointerUp(card);
    vi.advanceTimersByTime(600);
    expect(within(cards).queryByRole("checkbox")).toBeNull();
    fireEvent.pointerDown(card);
    vi.advanceTimersByTime(600);
    vi.useRealTimers();
    expect(await within(cards).findByRole("checkbox", { name: "Select: axl-1" })).toBeChecked();

    const u2 = userEvent.setup();
    await u2.click(screen.getByRole("button", { name: "Done selecting" }));
    expect(within(cards).queryByRole("checkbox")).toBeNull();
    await u2.click(screen.getByRole("button", { name: "Select" }));
    expect(within(cards).getAllByRole("checkbox")).toHaveLength(2);
    await u2.type(screen.getByRole("searchbox", { name: "Filter" }), "nothing");
    expect(screen.getByRole("status")).toHaveTextContent("No row matches “nothing”.");
  });
});
