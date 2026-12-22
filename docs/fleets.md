# Fleets

A fleet is a set of machines that can run Axle tasks without an agent session open at a
terminal. Each machine is a **node**: it advertises the harnesses installed on it and takes
queued runs that match. A node clones the task's GitHub repository, starts the selected
harness on the task, and reports its status and output to Axle. Local projects cannot run on a
fleet because nodes need to clone the repository from GitHub.

Nodes use their own signed-in harness accounts and machine environment. They do not share an
agent's session or credentials. If `AXL_SECRET_KEY` is configured, Axle can also issue a
short-lived GitHub App token to a run for repository access. See [Security](security.md#fleets)
and the [fleet settings](configuration.md#fleets).

## Connect a node

Open **Fleet** under **More › Admin**. In **Connect a node**, name the machine and create a
one-time enrollment code. The Fleet page shows the enrollment command and service command;
run them on the machine in that order. The code is shown once, works once, and expires after
15 minutes. The node needs `axl` installed and the harnesses you want it to run signed in.
See [Getting started](getting-started.md#next-steps) for the short path from an existing Axle
setup.

## Fleet page

The Fleet page (`/ui/fleet`) has three sections:

- **Nodes** shows each enrolled machine, its online or draining state, capacity, reported
  harnesses and versions, sign-in state, last heartbeat, and `axl` and platform versions.
  Drain a node to stop it taking new runs, or undrain it to make it available again. Removing
  a node revokes its token immediately; a run it holds is lost.
- **Queued and running** lists live runs and links to their detail pages.
- **Recent runs** lists the last 50 runs that ended.

The page refreshes its live content periodically. If there are no nodes, the connect form is
available below the lists.

## Run a task on the fleet

On a task page, the **Fleet** panel appears once a node is enrolled or the task has run on a
node. Choose an offered harness and select **Run on fleet**. Axle queues the task; a matching
node claims it, clones the repository, and starts the harness. The button opens the run detail
page. The project setting `fleet.default_harness` selects the initial harness.

Axle disables the action and explains why when the task cannot run, for example when it is
already queued or running, an agent currently holds it, no node offers the selected harness,
or the project has no GitHub repository. A task held by an ended fleet run offers **Run
follow-up**, which queues another run on that task. Fleet activity also appears in the task's
history and can raise notices in **Needs you**.

## Run detail page

A run page (`/ui/runs/{id}`) shows the run state and outcome, task, node, harness, attempt,
requester, timing, branch and any pull request. While a run is live, the page refreshes every
five seconds. It also displays the event history, summary or error when available, and the
node and harness log output.

Cancel a live run to stop the harness; the task stays where the run left it. After a run has
ended, **Retry** queues it again with the same harness. A retry is a new attempt linked to the
previous run. Runs can end successfully, fail, time out, be cancelled, or be lost when a node
stops reporting. Retry limits and runtime limits are set per project in
[Configuration](configuration.md#fleets).
