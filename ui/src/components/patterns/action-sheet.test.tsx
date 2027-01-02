import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { ActionSheet } from "./action-sheet";

describe("ActionSheet", () => {
  it("keeps Send off, with why, until a choice or a note is there", async () => {
    const sent = vi.fn();
    const user = userEvent.setup();
    render(
      <ActionSheet
        open
        onOpenChange={() => undefined}
        title="Reply"
        choices={["Yes", "No"]}
        note="Add a note (optional)"
        requireAny
        submitLabel="Reply"
        onSubmit={sent}
      />
    );
    const send = screen.getByRole("button", { name: "Reply" });
    expect(send).toBeDisabled();
    expect(screen.getByText("Choose one or write a note to send.")).toBeInTheDocument();
    await user.type(screen.getByLabelText("Add a note (optional)"), "later");
    await user.click(send);
    expect(sent).toHaveBeenCalledWith({ choice: undefined, note: "later" });
  });

  it("requires the note it asks for", () => {
    render(
      <ActionSheet
        open
        onOpenChange={() => undefined}
        title="Request changes"
        note="What to change"
        noteRequired
        submitLabel="Request changes"
        onSubmit={() => undefined}
      />
    );
    expect(screen.getByText("Fill in “What to change” to send.")).toBeInTheDocument();
  });
});
