import { useState } from "react";
import { ActionSheet } from "@/components/patterns/action-sheet";
import { PeerText, RowAction, TaskCard } from "@/components/patterns/task-card";
import { toast } from "@/components/ui/toast";
import { Section } from "./section";

const snooze = {
  label: "Hide for now",
  actions: [
    { label: "Snooze for 1 hour", onSelect: () => toast("success", "Card snoozed") },
    { label: "Dismiss", onSelect: () => toast("success", "Card dismissed") },
  ],
};

/** TaskCard in its states (a decision, a problem, a link as primary) and the ActionSheet. */
export function Cards() {
  const [open, setOpen] = useState(false);
  return (
    <Section title="TaskCard and ActionSheet">
      <div className="grid w-full grid-cols-1 gap-sm @min-[64rem]:grid-cols-2">
        <TaskCard
          aspect="amber"
          state="Waiting on you"
          kind="Blocked on you"
          title="Pick a database"
          href="#"
          meta={["acme › api", "from claude", "waiting 2 h", "high priority"]}
          primary={{ label: "Answer", onSelect: () => setOpen(true) }}
          more={[
            {
              label: "Actions",
              actions: [{ label: "Reply in the thread", onSelect: () => setOpen(true) }],
            },
            snooze,
          ]}
        >
          <PeerText>Which database should the board read from?</PeerText>
        </TaskCard>
        <TaskCard
          aspect="red"
          state="Problem"
          kind="CI failing"
          title="Board view"
          href="#"
          meta={["acme › web", "waiting 40 min"]}
          primary={{ label: "Open the PR", href: "#", external: true }}
          more={[snooze]}
        />
        <TaskCard
          aspect="red"
          state="Problem"
          kind="Node offline"
          title="macmini"
          href="#"
          meta={[]}
        />
      </div>
      <RowAction label="Restore" onSelect={() => toast("success", "Card restored")} />
      <ActionSheet
        open={open}
        onOpenChange={setOpen}
        title="Answer"
        choices={["Postgres", "SQLite"]}
        choicesLabel="Answer"
        choiceRequired
        note="Note (optional)"
        submitLabel="Answer"
        onSubmit={() => {
          setOpen(false);
          toast("success", "Answer: done");
        }}
      >
        <PeerText>Which database should the board read from?</PeerText>
      </ActionSheet>
    </Section>
  );
}
