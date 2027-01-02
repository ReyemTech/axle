import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { Input } from "@/components/ui/input";
import { FormField } from "./form-field";

describe("FormField", () => {
  it("labels the control and links its hint", () => {
    render(
      <FormField label="Title" hint="One line.">
        <Input />
      </FormField>
    );
    const input = screen.getByLabelText("Title");
    expect(input).toHaveAccessibleDescription("One line.");
    expect(input).not.toHaveAttribute("aria-invalid");
  });

  it("shows the error inline, in words, and marks the control invalid", () => {
    render(
      <FormField label="Priority" hint="low, normal or high" error="Not a priority.">
        <Input />
      </FormField>
    );
    const input = screen.getByLabelText("Priority");
    expect(input).toHaveAttribute("aria-invalid", "true");
    expect(input).toHaveAccessibleDescription("low, normal or high Error: Not a priority.");
    expect(screen.getByText("Error: Not a priority.")).toBeVisible();
  });

  it("needs no hint", () => {
    render(
      <FormField label="Name">
        <Input />
      </FormField>
    );
    expect(screen.getByLabelText("Name")).not.toHaveAttribute("aria-describedby");
  });
});
