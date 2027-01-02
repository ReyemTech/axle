import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { SelectionBar } from "./selection-bar";

describe("SelectionBar", () => {
  it("shows the count and the actions only while something is ticked", () => {
    const { rerender } = render(<SelectionBar count={0} actions={[]} />);
    expect(screen.queryByRole("region")).toBeNull();
    rerender(
      <SelectionBar
        count={2}
        actions={[{ label: "Start 2 tasks…", primary: true, onSelect: () => undefined }]}
      />
    );
    const bar = screen.getByRole("region", { name: "Selected tasks" });
    expect(bar).toHaveTextContent("2 selected");
    expect(bar).toHaveClass("sticky", "@min-[40rem]:hidden");
    expect(screen.getAllByRole("button", { name: "Start 2 tasks…" }).length).toBeGreaterThan(0);
  });
});
