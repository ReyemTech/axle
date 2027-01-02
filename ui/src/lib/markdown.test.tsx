import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { Markdown, safeHref } from "./markdown";

describe("Markdown", () => {
  it("renders headings, lists, code, marks and links as elements", () => {
    const { container } = render(
      <Markdown
        text={
          "# Plan\n\n1. Add a **replica**\n2. Use `flag`\n\n- one *soft*\n- two\n\n```\nlet x = 1;\n```\nSee [docs](https://example.com) and [home](/ui/board)."
        }
      />
    );
    expect(screen.getByText("Plan")).toHaveClass("text-title");
    expect(container.querySelectorAll("ol li")).toHaveLength(2);
    expect(container.querySelectorAll("ul li")).toHaveLength(2);
    expect(screen.getByText("replica").tagName).toBe("STRONG");
    expect(screen.getByText("soft").tagName).toBe("EM");
    expect(screen.getByText("flag").tagName).toBe("CODE");
    expect(container.querySelector("pre")?.textContent).toBe("let x = 1;");
    expect(screen.getByRole("link", { name: "docs" })).toHaveAttribute(
      "rel",
      "noopener noreferrer"
    );
    expect(screen.getByRole("link", { name: "home" })).not.toHaveAttribute("target");
  });

  it("never injects HTML and drops unsafe links", () => {
    const { container } = render(
      <Markdown
        text={'<script>alert(1)</script> [x](javascript:alert(1)) <img src=x onerror="y">'}
      />
    );
    expect(container.querySelector("script, img")).toBeNull();
    expect(container.textContent).toContain("<script>alert(1)</script>");
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("allows only http(s) and same-site paths", () => {
    expect(safeHref("https://a.b/c")).toBe(true);
    expect(safeHref("/ui/tasks/1")).toBe(true);
    expect(safeHref("//evil.com")).toBe(false);
    expect(safeHref("javascript:alert(1)")).toBe(false);
    expect(safeHref("data:text/html,x")).toBe(false);
    expect(safeHref("not a url")).toBe(false);
  });
});
