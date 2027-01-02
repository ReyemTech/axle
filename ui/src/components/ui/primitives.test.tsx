import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { renderApp } from "@/test/render";
import { AlertDialog, AlertDialogClose } from "./alert-dialog";
import { Button } from "./button";
import { Checkbox } from "./checkbox";
import { Collapsible } from "./collapsible";
import { Dialog, DialogClose, Sheet } from "./dialog";
import { DropdownMenu } from "./dropdown-menu";
import { RadioGroup, RadioItem } from "./radio-group";
import { Select } from "./select";
import { Switch } from "./switch";
import { Tab, Tabs, TabsList, TabsPanel } from "./tabs";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "./table";
import { Textarea } from "./textarea";
import { toast } from "./toast";
import { Tooltip } from "./tooltip";

const user = () => userEvent.setup();

describe("primitives", () => {
  it("Button defaults to type=button and takes variants", () => {
    renderApp(
      <Button variant="danger" size="sm" className="extra">
        Cancel
      </Button>
    );
    const b = screen.getByRole("button", { name: "Cancel" });
    expect(b).toHaveAttribute("type", "button");
    expect(b).toHaveClass("text-danger", "extra");
  });

  it("Select picks an option", async () => {
    const onValueChange = vi.fn();
    const u = user();
    renderApp(
      <Select
        label="Stage"
        options={[
          { value: "a", label: "Backlog" },
          { value: "b", label: "Ready" },
        ]}
        value="a"
        onValueChange={onValueChange}
      />
    );
    await u.click(screen.getByRole("combobox"));
    await u.click(await screen.findByRole("option", { name: "Ready" }));
    expect(onValueChange).toHaveBeenCalledWith("b");
  });

  it("Dialog and Sheet open from their trigger and close", async () => {
    const onOpenChange = vi.fn();
    const u = user();
    renderApp(
      <>
        <Dialog
          trigger={<Button>Rename</Button>}
          title="Rename project"
          description="Short form."
          onOpenChange={onOpenChange}
        >
          <DialogClose render={<Button>Done</Button>} />
        </Dialog>
        <Sheet trigger={<Button>Details</Button>} title="Task details" />
      </>
    );
    await u.click(screen.getByRole("button", { name: "Rename" }));
    expect(
      await screen.findByRole("dialog", { name: "Rename project" })
    ).toHaveAccessibleDescription("Short form.");
    await u.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() => {
      expect(onOpenChange).toHaveBeenLastCalledWith(false);
    });
    await u.click(screen.getByRole("button", { name: "Details" }));
    expect(await screen.findByRole("dialog", { name: "Task details" })).toBeInTheDocument();
  });

  it("a controlled Dialog and AlertDialog follow open", async () => {
    const onOpenChange = vi.fn();
    const { unmount } = renderApp(<Dialog title="Controlled" open />);
    expect(await screen.findByRole("dialog", { name: "Controlled" })).toBeInTheDocument();
    unmount();
    renderApp(
      <>
        <AlertDialog
          title="Revoke?"
          description="It stops at once."
          open
          onOpenChange={onOpenChange}
          actions={<AlertDialogClose render={<Button>Close</Button>} />}
        />
      </>
    );
    await user().click(await screen.findByRole("button", { name: "Close" }));
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  it("DropdownMenu runs the chosen action and skips a disabled one", async () => {
    const copy = vi.fn();
    const u = user();
    renderApp(
      <DropdownMenu
        trigger={<Button>More</Button>}
        actions={[
          { label: "Copy id", onSelect: copy },
          { label: "Cancel task", onSelect: vi.fn(), danger: true, disabled: true },
        ]}
      />
    );
    await u.click(screen.getByRole("button", { name: "More" }));
    expect(await screen.findByRole("menuitem", { name: "Cancel task" })).toHaveAttribute(
      "aria-disabled",
      "true"
    );
    await u.click(screen.getByRole("menuitem", { name: "Copy id" }));
    expect(copy).toHaveBeenCalledOnce();
  });

  it("Tooltip opens on hover and on focus, and closes on Escape", async () => {
    const u = user();
    renderApp(
      <Tooltip content="Extra words">
        <Button>Hover me</Button>
      </Tooltip>
    );
    const trigger = screen.getByRole("button", { name: "Hover me" });
    await u.hover(trigger);
    const tip = await screen.findByText("Extra words");
    // It must fit its words: a named-spacing width (`max-w-xs` is 4px here) squeezed it.
    expect(tip).toHaveClass("max-w-80");
    await u.unhover(trigger);
    await waitFor(() => {
      expect(screen.queryByText("Extra words")).toBeNull();
    });
    await u.tab();
    expect(trigger).toHaveFocus();
    expect(await screen.findByText("Extra words")).toBeInTheDocument();
    await u.keyboard("{Escape}");
    await waitFor(() => {
      expect(screen.queryByText("Extra words")).toBeNull();
    });
  });

  it("toast() shows the title and description", async () => {
    renderApp(<p>page</p>);
    toast("error", "Could not start", "The lease is held.");
    toast("info", "Saved");
    expect(await screen.findByText("Could not start")).toBeInTheDocument();
    expect(screen.getByText("The lease is held.")).toBeInTheDocument();
  });

  it("Checkbox, Switch, RadioGroup, Tabs and Collapsible toggle", async () => {
    const u = user();
    renderApp(
      <>
        <Checkbox aria-label="Pick" />
        <Switch aria-label="Live" />
        <RadioGroup aria-label="Theme" defaultValue="a">
          <RadioItem value="a">Light</RadioItem>
          <RadioItem value="b">Dark</RadioItem>
        </RadioGroup>
        <Tabs defaultValue="one">
          <TabsList>
            <Tab value="one">One</Tab>
            <Tab value="two">Two</Tab>
          </TabsList>
          <TabsPanel value="one">first panel</TabsPanel>
          <TabsPanel value="two">second panel</TabsPanel>
        </Tabs>
        <Collapsible label="More">hidden body</Collapsible>
        <Textarea aria-label="Body" />
      </>
    );
    await u.click(screen.getByRole("checkbox", { name: "Pick" }));
    expect(screen.getByRole("checkbox", { name: "Pick" })).toBeChecked();
    await u.click(screen.getByRole("switch", { name: "Live" }));
    expect(screen.getByRole("switch", { name: "Live" })).toBeChecked();
    await u.click(screen.getByRole("radio", { name: "Dark" }));
    expect(screen.getByRole("radio", { name: "Dark" })).toBeChecked();
    await u.click(screen.getByRole("tab", { name: "Two" }));
    expect(screen.getByText("second panel")).toBeVisible();
    await u.click(screen.getByRole("button", { name: "More" }));
    expect(screen.getByText("hidden body")).toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: "Body" })).toBeInTheDocument();
  });

  it("Table renders its parts", () => {
    renderApp(
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Task</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          <TableRow>
            <TableCell>axl-1</TableCell>
          </TableRow>
        </TableBody>
      </Table>
    );
    expect(screen.getByRole("cell", { name: "axl-1" })).toBeInTheDocument();
  });
});
