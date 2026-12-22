# Overnight autonomy

## Situation

You leave agents running when you stop for the day. Some have unfinished tasks; the board
has open tasks nobody has started.

## What breaks without Axle

- An agent stops to ask itself whether to continue, and waits all night.
- Open tasks sit while sessions are idle.
- An agent that does keep going can burn through the subscription quota you need tomorrow.

## What Axle does

With `work.autonomy` on for a project:

- **Resume.** A session idle for 15 minutes while holding an unfinished task is nudged: a
  new turn starts with a prompt that says why and what to do next. With no progress the
  nudges back off (5, 15, 30 minutes, then hourly). After 3 nudges with no progress the
  task shows in Needs you as **No progress**.
- **Pick up.** An open task that has sat unclaimed is offered to an idle agent of the
  project, its own unfinished work first.
- **Chain.** An agent that just finished a task of the project, and holds nothing, gets the
  next task in the pick order at once.
- **Quota gate.** A session is not woken when its account is at the project's limit
  (80 % of its 5-hour or weekly window by default), so new work never spends a quota near
  its end.
- **Quiet hours.** Wakes for a project can be held during set hours and placed when they
  end.

## Features used

- [Autonomy](../concepts.md#autonomy)
- [Harness limits and autonomy's gate](../concepts.md#harness-limits-and-autonomys-gate)
- [Wake-ups](../concepts.md#wake-ups) (quiet hours, per-session caps)
- [Claude Code statusline reader](../cli.md#claude-code-statusline-reader)
- [Settings](../web-ui.md#settings)

## Limits

- **Opt-in.** `work.autonomy` is off by default, per project.
- **Quiet hours hold wakes.** During a project's `work.quiet_hours` nothing is woken for
  it, autonomy included; the work waits until the hours end.
- **The gate needs a fresh reading.** A subscription session is woken only when its
  account has a usable rate-limit reading: under 15 minutes old and from the current
  window. A stale or missing reading holds it.
- **Claude Code needs the statusline reader.** Claude Code passes its rate limits only to
  its statusline, so Claude Code subscription sessions are only woken by autonomy after
  `axl install --statusline`. Codex reports its own.
- **Plans still wait for you.** Autonomy never approves a plan.
- A session can only be woken when its harness has a wake channel; pull-only harnesses are
  not nudged.
