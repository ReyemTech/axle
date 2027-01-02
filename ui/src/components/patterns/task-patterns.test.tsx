// The patterns the task page added: ActionDialog, the fields, TabPanels, InlineButton, the
// head card's More actions, and a toast's Undo.
import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { toast } from "@/components/ui/toast";
import { renderApp } from "@/test/render";
import { ActionDialog } from "./action-dialog";
import { ConfirmDialog } from "./confirm-dialog";
import { CheckField, ChoiceField, TextAreaField, TextField } from "./fields";
import { HeadActions } from "./head-actions";
import { InlineButton } from "./inline-button";
import { PageHead } from "./page-head";
import { TabPanels } from "./tab-panels";

function Form({ onSubmit, onReject }: { onSubmit: (v: string) => void; onReject: () => void }) {
  const [note, setNote] = useState("");
  const [line, setLine] = useState("");
  const [pick, setPick] = useState("a");
  const [ok, setOk] = useState(false);
  return (
    <ActionDialog
      open
      onOpenChange={() => undefined}
      title="Approve plan"
      description="Read it first."
      submitLabel="Approve plan"
      secondary={{ label: "Reject", onSelect: onReject }}
      disabled={note === "" || !ok}
      onSubmit={() => onSubmit(`${note}|${line}|${pick}`)}
    >
      <TextAreaField label="Note" value={note} onChange={setNote} hint="Say why" required />
      <TextField
        label="Line"
        value={line}
        onChange={setLine}
        placeholder="one line"
        error="too short"
      />
      <ChoiceField
        label="Path"
        value={pick}
        onChange={setPick}
        options={[
          { value: "a", label: "Path A" },
          { value: "b", label: "Path B" },
          { value: "c", label: "Path C", disabled: true },
        ]}
      />
      <CheckField label="Also approve the risk" checked={ok} onChange={setOk} />
    </ActionDialog>
  );
}

describe("ActionDialog and the fields", () => {
  it("submits only once its fields allow it, with the verb on the button", async () => {
    const onSubmit = vi.fn();
    const onReject = vi.fn();
    renderApp(<Form onSubmit={onSubmit} onReject={onReject} />);
    const dialog = screen.getByRole("dialog", { name: "Approve plan" });
    const submit = within(dialog).getByRole("button", { name: "Approve plan" });
    expect(submit).toBeDisabled();
    await userEvent.type(within(dialog).getByLabelText("Note"), "fine");
    await userEvent.type(within(dialog).getByLabelText("Line"), "x");
    expect(within(dialog).getByText("Error: too short")).toBeInTheDocument();
    await userEvent.click(within(dialog).getByText("Path B"));
    await userEvent.click(within(dialog).getByRole("checkbox"));
    await userEvent.click(submit);
    expect(onSubmit).toHaveBeenCalledWith("fine|x|b");
    await userEvent.click(within(dialog).getByRole("button", { name: "Reject" }));
    expect(onReject).toHaveBeenCalledOnce();
  });

  it("says it is working while the write runs", () => {
    renderApp(
      <ActionDialog
        open
        onOpenChange={() => undefined}
        title="Merge"
        submitLabel="Merge PR"
        pending
      />
    );
    expect(screen.getByRole("button", { name: "Working…" })).toBeDisabled();
  });

  it("is read-only without a submit", () => {
    renderApp(<ActionDialog open onOpenChange={() => undefined} title="Plan" />);
    expect(
      within(screen.getByRole("dialog"))
        .getAllByRole("button")
        .map((b) => b.textContent)
    ).toEqual(["Close"]);
  });
});

describe("HeadActions with More actions", () => {
  it("keeps rare actions in the menu, Cancel last below a divider in danger text", async () => {
    const cancel = vi.fn();
    const { container } = renderApp(
      <HeadActions
        actions={[
          { label: "Merge…", onSelect: vi.fn(), primary: true },
          { label: "Recheck", onSelect: vi.fn() },
          { label: "Details…", onSelect: vi.fn(), more: true },
          { label: "Cancel task…", onSelect: cancel, more: true, danger: true, separator: true },
        ]}
      />
    );
    const wide = container.children[0] as HTMLElement;
    expect(
      within(wide)
        .getAllByRole("button")
        .map((b) => b.textContent)
    ).toEqual(["Merge…", "Recheck", "More actions"]);
    await userEvent.click(within(wide).getByRole("button", { name: "More actions" }));
    const menu = await screen.findByRole("menu");
    expect(
      within(menu)
        .getAllByRole("menuitem")
        .map((m) => m.textContent)
    ).toEqual(["Details…", "Cancel task…"]);
    expect(within(menu).getByRole("separator")).toBeInTheDocument();
    const last = within(menu).getByRole("menuitem", { name: "Cancel task…" });
    expect(last).toHaveClass("text-danger");
    await userEvent.click(last);
    expect(cancel).toHaveBeenCalledOnce();
  });

  it("shows a visible danger action as a danger button", () => {
    const { container } = renderApp(
      <HeadActions actions={[{ label: "Cancel task…", onSelect: vi.fn(), danger: true }]} />
    );
    expect(within(container.children[0] as HTMLElement).getByRole("button")).toHaveClass(
      "text-danger"
    );
  });
});

describe("the small task patterns", () => {
  it("TabPanels shows one panel at a time behind labelled tabs", async () => {
    renderApp(
      <TabPanels
        label="Panels"
        tabs={[
          { value: "t", label: "Thread", content: <p>the thread</p> },
          { value: "d", label: "Delivery", content: <p>the delivery</p> },
        ]}
      />
    );
    expect(screen.getByText("the thread")).toBeVisible();
    await userEvent.click(screen.getByRole("tab", { name: "Delivery" }));
    expect(screen.getByText("the delivery")).toBeVisible();
  });

  it("InlineButton runs its click", async () => {
    const click = vi.fn();
    renderApp(<InlineButton onClick={click}>Show older history</InlineButton>);
    await userEvent.click(screen.getByRole("button", { name: "Show older history" }));
    expect(click).toHaveBeenCalledOnce();
  });

  it("PageHead carries block facts under the title", () => {
    renderApp(<PageHead title="A task" facts={<dl aria-label="Facts" />} />);
    expect(screen.getByRole("heading", { level: 1 }).parentElement).toContainElement(
      screen.getByLabelText("Facts")
    );
  });

  it("ConfirmDialog opens without a trigger when controlled", async () => {
    const confirm = vi.fn();
    renderApp(
      <ConfirmDialog
        open
        onOpenChange={() => undefined}
        title="Cancel task"
        description="It ends."
        confirmLabel="Cancel task"
        danger
        onConfirm={confirm}
      />
    );
    await userEvent.click(screen.getByRole("button", { name: "Cancel task" }));
    expect(confirm).toHaveBeenCalledOnce();
  });

  it("a toast can carry Undo", async () => {
    const undo = vi.fn();
    renderApp(<p>page</p>);
    toast("success", "Started", undefined, { label: "Undo", onClick: undo });
    await userEvent.click(await screen.findByRole("button", { name: "Undo" }));
    expect(undo).toHaveBeenCalledOnce();
  });
});
