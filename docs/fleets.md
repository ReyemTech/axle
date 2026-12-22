# Fleets

A fleet is a set of machines intended to run Axle tasks without an agent session open at a
terminal. Each machine is a **node**: it advertises its installed harnesses and takes queued
runs that match. A node clones the task's GitHub repository, starts the selected harness on
the task, and reports status and output to Axle. Local projects cannot run on a fleet because
nodes need to clone the repository from GitHub.

**New node enrollment is not available in this release.** The Fleet page's Connect a node
section explains that it needs the `axl node` command, which arrives in a later release;
submitting the form does not issue an enrollment code. If a deployment already has an enrolled
node, the task page may still queue a run, but this release does not include the node command
needed to execute it. The sections below describe the intended pages and flows once node
support ships.

Nodes are designed to use their own signed-in harness accounts and machine environment,
without sharing an agent's session or credentials. If `AXL_SECRET_KEY` is configured, Axle can
also issue a short-lived GitHub App token to a run for repository access. See
[Security](security.md#fleets) and the [fleet settings](configuration.md#fleets).

## Fleet page

The Fleet page (`/ui/fleet`) shows enrolled nodes, queued and running runs, and recent runs.
The Nodes section reports each machine's state, capacity, harnesses and versions, sign-in
state, last heartbeat, and `axl` and platform versions. The run sections link to run detail
pages; Recent runs is limited to the last 50 ended runs. The page refreshes its live content
periodically.

The page also has a **Connect a node** section. Node enrollment is not available in this
release, so the page explains that the `axl node` command is needed and does not offer a
working enrollment flow. Once node support ships, the intended flow is to name a machine,
create a one-time enrollment code, then run the displayed enrollment and service commands on
that machine. The code is designed to work once and expire after 15 minutes. A node needs
`axl` installed and its harnesses signed in.

## Run a task on the fleet

Once node support ships, the task page's **Fleet** panel will let you choose a harness and
queue the task with **Run on fleet**. A matching node will claim it, clone the repository, and
start the harness; the action will open the run detail page. Until then, an already enrolled
node can allow a run to be queued, but a supported node command is not available to execute
it. The project's `fleet.default_harness` setting selects the initial
harness.

The panel is designed to explain when a task cannot run, such as when it is already queued or
running, an agent currently holds it, no node offers the selected harness, or the project has
no GitHub repository. A task held by an ended fleet run can offer **Run follow-up** to queue
another run on that task. Fleet activity can appear in the task's history and raise notices in
**Needs you**.

## Run detail page

Once fleet runs are available, a run page (`/ui/runs/{id}`) shows the run state and outcome,
task, node, harness, attempt, requester, timing, branch and any pull request. While a run is
live, the page refreshes every five seconds. It also displays the event history, summary or
error when available, and node and harness log output.

The intended controls let you cancel a live run or retry an ended run with the same harness.
A retry is a new attempt linked to the previous run. Runs can end successfully, fail, time
out, be cancelled, or be lost when a node stops reporting. Retry limits and runtime limits are
set per project in [Configuration](configuration.md#fleets).
