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

  it("opens from `open`, lists its body and can hold the confirm back", async () => {
    const onOpenChange = vi.fn();
    render(
      <ConfirmDialog
        open
        onOpenChange={onOpenChange}
        title="Start 2 tasks?"
        description="They become work."
        body={
          <ul aria-label="Will act on">
            <li>One</li>
          </ul>
        }
        confirmLabel="Start 2 tasks"
        confirmDisabled
        onConfirm={() => undefined}
      />
    );
    expect(await screen.findByRole("alertdialog", { name: "Start 2 tasks?" })).toBeInTheDocument();
    expect(screen.getByRole("list", { name: "Will act on" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Start 2 tasks" })).toBeDisabled();
    await userEvent.setup().click(screen.getByRole("button", { name: "Keep it" }));
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });
});
