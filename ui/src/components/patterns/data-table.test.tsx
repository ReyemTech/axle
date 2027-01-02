import { render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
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
});
