import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { renderApp } from "@/test/render";
import { BarChart } from "./bar-chart";
import { SelectField } from "./select-field";
import { StatGrid } from "./stat-grid";

describe("StatGrid", () => {
  it("names each figure, with its exact value in words", () => {
    render(
      <StatGrid
        label="Totals"
        stats={[
          { label: "Input", value: "1.2k", detail: "1,234 tokens" },
          { label: "Cost", value: "$3.40" },
        ]}
      />
    );
    const grid = screen.getByLabelText("Totals");
    expect(within(grid).getByText("Input").tagName).toBe("DT");
    expect(within(grid).getByText("1,234 tokens")).toBeInTheDocument();
    expect(within(grid).getAllByRole("definition")).toHaveLength(3);
  });
});

describe("BarChart", () => {
  it("draws a bar per value against the largest, each with its text", () => {
    const { container } = render(
      <BarChart
        label="Tokens per day"
        bars={[
          { key: "a", label: "Mon", value: 50 },
          { key: "b", label: "Tue", value: 100 },
          { key: "c", label: "Wed", value: 0 },
        ]}
      />
    );
    expect(screen.getByRole("img", { name: "Tokens per day" })).toBeInTheDocument();
    const heights = Array.from(container.querySelectorAll("rect")).map((r) =>
      r.getAttribute("height")
    );
    expect(heights).toEqual(["50", "100", "0"]);
    expect(screen.getByText("Wed")).toBeInTheDocument();
  });

  it("draws nothing for no values", () => {
    const { container } = render(<BarChart label="Empty" bars={[]} />);
    expect(container.querySelectorAll("rect")).toHaveLength(0);
    expect(container.querySelector("figcaption")).toBeNull();
  });
});

describe("SelectField", () => {
  it("reports the option picked", async () => {
    const pick = vi.fn();
    renderApp(
      <SelectField
        label="Range"
        value="7"
        onValueChange={pick}
        options={[
          { value: "7", label: "Last 7 days" },
          { value: "30", label: "Last 30 days" },
        ]}
      />
    );
    await userEvent.click(screen.getByRole("combobox"));
    await userEvent.click(await screen.findByRole("option", { name: "Last 30 days" }));
    expect(pick).toHaveBeenCalledWith("30");
  });
});
