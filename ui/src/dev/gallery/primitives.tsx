// Every primitive in every state. The gallery may show primitives directly; pages may not.
import { useState } from "react";
import { AlertDialog, AlertDialogClose } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Collapsible } from "@/components/ui/collapsible";
import { Combobox } from "@/components/ui/combobox";
import { Dialog, DialogClose, Sheet } from "@/components/ui/dialog";
import { DropdownMenu } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { RadioGroup, RadioItem } from "@/components/ui/radio-group";
import { Select, type Option } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Tab, Tabs, TabsList, TabsPanel } from "@/components/ui/tabs";
import { Textarea } from "@/components/ui/textarea";
import { toast } from "@/components/ui/toast";
import { Tooltip } from "@/components/ui/tooltip";
import { Section } from "./section";

const stages: Option[] = [
  { value: "backlog", label: "Backlog" },
  { value: "ready", label: "Ready" },
  { value: "review", label: "Review" },
];

export function Primitives() {
  const [stage, setStage] = useState<string | null>("ready");
  const [agent, setAgent] = useState<Option | null>(null);
  return (
    <>
      <Section title="Button">
        <Button variant="primary">Start task</Button>
        <Button>Plan this</Button>
        <Button variant="danger">Cancel task</Button>
        <Button variant="ghost">Dismiss</Button>
        <Button size="sm">Small</Button>
        <Button variant="primary" disabled>
          Disabled
        </Button>
      </Section>
      <Section title="Input and Textarea">
        <Input aria-label="Title" placeholder="Title" />
        <Input aria-label="Filled" defaultValue="A filled input" />
        <Input aria-label="Invalid" aria-invalid defaultValue="Invalid" />
        <Input aria-label="Disabled" disabled defaultValue="Disabled" />
        <Textarea aria-label="Message" placeholder="Write a message" />
      </Section>
      <Section title="Select and Combobox">
        <Select label="Stage" options={stages} value={stage} onValueChange={setStage} />
        <Select label="Empty" options={stages} value={null} onValueChange={() => undefined} />
        <Select
          label="Disabled"
          options={stages}
          value="ready"
          onValueChange={() => undefined}
          disabled
        />
        <Combobox
          label="Agent"
          groups={[
            {
              label: "Agents",
              items: [
                { value: "a", label: "claude on macmini" },
                { value: "b", label: "codex on creed" },
              ],
            },
          ]}
          value={agent}
          onValueChange={setAgent}
        />
      </Section>
      <Section title="Checkbox, RadioGroup and Switch">
        <label className="inline-flex items-center gap-sm">
          <Checkbox /> Unchecked
        </label>
        <label className="inline-flex items-center gap-sm">
          <Checkbox defaultChecked /> Checked
        </label>
        <label className="inline-flex items-center gap-sm">
          <Checkbox disabled /> Disabled
        </label>
        <RadioGroup defaultValue="one" aria-label="Example choice">
          <RadioItem value="one">First</RadioItem>
          <RadioItem value="two">Second</RadioItem>
          <RadioItem value="three" disabled>
            Disabled
          </RadioItem>
        </RadioGroup>
        <label className="inline-flex items-center gap-sm">
          <Switch /> Off
        </label>
        <label className="inline-flex items-center gap-sm">
          <Switch defaultChecked /> On
        </label>
      </Section>
      <Section title="Tabs and Collapsible">
        <Tabs defaultValue="plan" className="w-full">
          <TabsList>
            <Tab value="plan">Plan</Tab>
            <Tab value="thread">Thread</Tab>
            <Tab value="events" disabled>
              Events
            </Tab>
          </TabsList>
          <TabsPanel value="plan">The plan tab.</TabsPanel>
          <TabsPanel value="thread">The thread tab.</TabsPanel>
        </Tabs>
        <Collapsible label="Closed section">Hidden until opened.</Collapsible>
        <Collapsible label="Open section" defaultOpen>
          Shown from the start.
        </Collapsible>
      </Section>
      <Section title="Dialog, Sheet, AlertDialog, Tooltip, DropdownMenu and Toast">
        <Dialog
          trigger={<Button>Open dialog</Button>}
          title="Rename project"
          description="A dialog holds a short form."
        >
          <Input aria-label="Name" defaultValue="agent-coordination" />
          <DialogClose render={<Button variant="primary">Done</Button>} />
        </Dialog>
        <Sheet
          trigger={<Button>Open sheet</Button>}
          title="Task details"
          description="A sheet slides in from the right."
        >
          <DialogClose render={<Button>Close</Button>} />
        </Sheet>
        <AlertDialog
          trigger={<Button variant="danger">Open alert</Button>}
          title="Revoke this device?"
          description="Its token stops working at once."
          actions={<AlertDialogClose render={<Button>Close</Button>} />}
        />
        <Tooltip content="Extra words on hover">
          <Button>Hover for a tooltip</Button>
        </Tooltip>
        <DropdownMenu
          trigger={<Button>More actions</Button>}
          actions={[
            { label: "Copy id", onSelect: () => undefined },
            { label: "Disabled action", onSelect: () => undefined, disabled: true },
            { label: "Cancel task", onSelect: () => undefined, danger: true },
          ]}
        />
        <Button onClick={() => toast("success", "Task started")}>Success toast</Button>
        <Button onClick={() => toast("error", "Could not start the task", "The lease is held.")}>
          Error toast
        </Button>
        <Button onClick={() => toast("info", "Settings saved")}>Info toast</Button>
      </Section>
    </>
  );
}
