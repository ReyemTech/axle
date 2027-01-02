import { render } from "@testing-library/react";
import { expect, it } from "vitest";
import { Markdown } from "./markdown";

it("shows the server's rendered markdown as it came", () => {
  const { container } = render(<Markdown html="<p><strong>Ship</strong> it</p>" />);
  expect(container.querySelector(".md strong")?.textContent).toBe("Ship");
});
