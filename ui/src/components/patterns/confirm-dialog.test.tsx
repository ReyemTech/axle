import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { Button } from "@/components/ui/button";
import { ConfirmDialog } from "./confirm-dialog";

function setup(danger?: boolean) {
  const onConfirm = vi.fn();
  render(
    <ConfirmDialog
      trigger={<Button>Cancel task</Button>}
      title="Cancel axl-1?"
      description="The agent stops."
      confirmLabel="Yes, cancel it"
      onConfirm={onConfirm}
      {...(danger === undefined ? {} : { danger })}
    />
  );
  return { onConfirm, user: userEvent.setup() };
}

describe("ConfirmDialog", () => {
  it("asks first, and runs the action only on confirm", async () => {
    const { onConfirm, user } = setup(true);
    await user.click(screen.getByRole("button", { name: "Cancel task" }));
    expect(await screen.findByRole("alertdialog", { name: "Cancel axl-1?" })).toBeInTheDocument();
    expect(screen.getByText("The agent stops.")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Yes, cancel it" }));
    expect(onConfirm).toHaveBeenCalledOnce();
  });

  it("does nothing when kept", async () => {
    const { onConfirm, user } = setup();
    await user.click(screen.getByRole("button", { name: "Cancel task" }));
    await user.click(await screen.findByRole("button", { name: "Keep it" }));
    expect(onConfirm).not.toHaveBeenCalled();
  });
});
