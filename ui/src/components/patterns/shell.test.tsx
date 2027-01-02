import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { Shell } from "./shell";

describe("Shell", () => {
  it("frames the page under the top bar", () => {
    render(<Shell>page body</Shell>);
    expect(screen.getByRole("banner")).toHaveTextContent("Axle");
    expect(screen.getByRole("main")).toHaveTextContent("page body");
  });
});
