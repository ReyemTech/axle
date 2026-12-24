# Fleets 5/7: automatic dispatch through autonomy, and tier limits (`FleetPolicy`)

Design: `docs/superpowers/specs/2026-12-11-fleets-design.md`, phase 5 ("Automatic dispatch",
"Tier limits (SaaS seams)", scheduler rule 6 "Capacity", lifecycle step 1 "the live run is
the task's reservation"). Task `axl-662d49b4`.

## Scope

In: autonomy's pick-up and chain pass queues a fleet run for a task no idle session can
take; a `FleetPolicy` seam whose concurrency limit the store enforces in guarded SQL.

Out (follow-ups): automatic follow-up runs from settle triggers beyond what
`delivery/followup.rs` already does, `node_enrollment` admission, the hosted-only limits
(`max_concurrent_hosted`, `hosted_seconds_per_period`, `allowed_placements`, `max_runtime`),
`RunFinished` and `fleet_run_usage`, the unclaimed-alert reason "tier limit".

Placement (PR #733) landed while this was built: an autonomous run carries the project's
`fleet.node` / `fleet.labels` selector, and only nodes `store::placeable` admits count for the
subscription gate and the capacity bound.

## Decision taken by default: auto dispatch is off unless enabled

The design says automatic dispatch "has no settings of its own", but the plan-gated section
reads "if the project's dispatch is `auto`". That leaves open whether an existing project with
autonomy `pickup`/`chain` and an enrolled node starts queueing runs on upgrade. Safest
default: **off**. A new per-project bool `fleet.auto_dispatch` (default `false`) turns it on.
Every other gate is autonomy's, unchanged.

## How it fits autonomy's gates

`AutonomyService::run_pass` reaches `pickup_pass` only when autonomy's mode picks up and the
project gates (autonomy off, wake-ups paused, quiet hours) hold nothing. The pick-up
candidates are autonomy's own (`pickup_many`: sit time, offer backoff, blockers, children,
session reservations). So off, paused and quiet hours queue nothing by construction.

Inside `pickup_pass`, after the chain and pick-up routes, every offered task that was not
routed because no idle, eligible session was left is handed to `autonomy/fleet.rs`
(`dispatch`), which queues a run when all of these hold:

1. `fleet.auto_dispatch` is on for the project, and the project is a GitHub project.
2. The project's API holds (`status.api_holds`: daily budget, owner-wide budget, unpriced
   usage) are empty. A `local` credential may be an API key, so a budget hit holds runs too.
3. An active, online node offers the project's `fleet.default_harness` signed in at an
   accepted version, and the subscription gate keeps it: the node's account readings
   (`account_limits` rows of host = node name, that harness) go through
   `capacity::headroom_of` and `capacity::gate` at `work.autonomy_limit_percent`, exactly as
   sessions do (fail-open on no reading, as the capacity module's contract says).
4. The store's guarded insert admits it (below).

The subscription gate holds at claim too (`ClaimOffer::held_autonomy`): `FleetService::claim`
lists the offered harnesses whose account on the claiming node is over the owner-level
`work.autonomy_limit_percent`, and the claim statement skips `reason = 'autonomy'` runs on
them, so a held node never takes an autonomous run another node's headroom admitted.

A task routed to a session is never queued (it left the offer), and a route that queued a
wake (`RouteOutcome::Queued`) or was refused by a pass-wide gate stops the fleet step too.

## Never double-dispatch

- **Session first, then run, same pass:** only tasks no session was routed to reach
  `dispatch`.
- **Run, then session, later passes:** `autonomy_open_tasks_many` (both backends) skips a
  task with a live run (`queued`, `claimed`, `preparing`, `running`), so pick-up and chain
  never offer it to a session; the claim guard (`unreserved!`) already refuses any other
  session's claim.
- **Run, then run:** the partial unique index allows one live run per task, and the guarded
  insert returns `AlreadyLive`.
- **Run, then session reservation:** `reserve_session` (both backends) refuses a new job for a
  task with a live run, under the same task lock the queue takes, so the new-task fan-out and
  the wake queue never reserve a session for it.
- **Session reservation, then run:** the autonomous insert carries `unreserved_only`, adding
  `NOT EXISTS (session with wake_task_id = task AND wake_until > now)` to its `WHERE`, so a
  task the new-task fan-out or the wake queue just reserved a session for is not queued.

## `FleetPolicy`

`src/service/fleet_policy.rs`, re-exported from `axle::embed`:

```rust
pub trait FleetPolicy: Send + Sync {
    fn fleet_limits(&self, ctx: &PolicyCtx) -> FleetLimits { FleetLimits::default() }
}
#[non_exhaustive] #[derive(Default)]
pub struct FleetLimits { pub max_concurrent_runs: Option<u32> }
pub struct BuiltinFleetPolicy; // no limits
```

Held next to the lifecycle policy in `Lifecycle` (same scope, same `PolicyCtx`), set by
`ServerBuilder::with_fleet_policy` → `AppState::with_fleet_policy`. `LifecyclePolicy` and its
parity tests are untouched.

## Guarded-SQL limit

`max_concurrent_runs` = N is enforced in two statements, on both backends:

- **Claim** (`ClaimOffer::max_running`): the claim picks a run only while the scope's held
  runs (`claimed`, `preparing`, `running`) are fewer than N. A refused claim leaves the run
  `queued`.
- **Autonomous queue** (`NewRun::max_live`, the kept nodes' total capacity capped by N): the
  insert's `WHERE` adds "the scope's live runs are fewer than `max_live`", so autonomy
  reserves at most N tasks and never more than the nodes can start; the (N+1)th returns
  `QueueRefusal::Limit(N)` and the pass stops queueing for that project. A human's
  **Run on fleet** passes `None` and stays queued until a claim admits it (design: "a refused
  admission is a run that stays queued").

On Postgres both take a per-scope advisory lock (`FLEET_LIMIT_LOCK`, "axln") first, before
any row lock, only when a limit is set, so two replicas cannot both count N−1. SQLite's single
writer serialises them already.

## Files

- `src/settings.rs`: `fleet.auto_dispatch` key and accessor.
- `src/service/fleet_policy.rs` (new), `src/service/lifecycle.rs` (holds it),
  `src/service/mod.rs`, `src/embed/{builder,mod}.rs`, `src/http/mod.rs`.
- `src/store/fleet.rs`: `NewRun::{max_live, unreserved_only}`, `ClaimOffer::max_running`,
  `QueueRefusal::Limit`.
- `src/store/{sqlite,postgres}/fleet.rs`: the guards; `.../autonomy.rs`: the live-run skip.
- `src/service/autonomy/{mod,fleet}.rs`: the dispatch step.
- `src/service/fleet.rs`: the claim reads the policy; callers of the new fields.
- Docs: `docs/fleets.md`, `docs/configuration.md`, `docs/embedding.md` if it lists seams.

No migration: no column or table is added.

## Tests

- `tests/autonomy_fleet.rs` (wake area): one run queued when no session is idle and none on
  the next tick; an idle session takes the task and no run is queued; autonomy off, the
  setting off, quiet hours and an API budget hit queue nothing.
- `tests/store_fleet.rs` (`store_matrix!`): the autonomous queue stops at the policy limit;
  the claim stops at the running limit; a reserved task is not queued.
- Unit: `BuiltinFleetPolicy` returns no limits.
