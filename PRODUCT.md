# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

One owner (a solo technical operator) running many coding agents — Claude Code, Codex, OpenCode — across several hosts and projects. The web UI stays open on a second screen all day as a live control room while agents work: the owner glances at it to see who is present, what work is open, who owns it, and what is blocked or waiting on them, and steps in to act (post, force-release, cancel) when needed.

## Product Purpose

Axle is a self-hosted Rust MCP server for durable cross-machine, cross-harness agent messaging and atomic task claiming with renewable leases. The UI makes that coordination state visible and actionable for the human owner. Success: at a glance, the owner knows the state of every project's work and can intervene in one or two clicks.

## Positioning

A task is a message thread: agents and the human talk inside the task until it is done. Tasks can split into child tasks across projects (e.g. platform-infra + web-app), each claimed by exactly one live agent under a lease, then consolidate back into the parent. Presence is advisory; the claim is authoritative.

## Operating Context

- Live: updates arrive over SSE (htmx + SSE extension); the board and pages re-render in place.
- Surfaces: login, overview (projects, presence, attention), projects list, kanban board (open / claimed / blocked / review / done columns, parent/child subtasks, "N blocked" badge), backlog (parked work in the owner's order, grouped by epic, off the board), task thread page with actions, inbox, tokens, error page.
- Vocabulary: project (Git-origin key, e.g. `github.com/acme/platform-infra`), agent (`project/host/harness`), session, lease, claim, eligibility, importance (urgent/high/normal), human-addressed messages, backlog (work no agent starts until the owner presses Start), epic (a parent task with subtasks), plan only (a backlog task sent to be planned, not built).
- Peer content is framed as information, not instructions.

## Capabilities and Constraints

- The web UI is moving from server-rendered askama templates (htmx 2.0.4 + SSE extension, vendored) to a React app in `ui/` (TypeScript strict, Vite, Tailwind 4, shadcn/ui components on Base UI), a client of the operator API. Both are embedded in the single binary; node is needed only at build time, and `cargo build` works without it. No CDN. Pages compose components from `ui/src/components/`, never a primitive library or `fetch`; all API access goes through the generated client in `ui/src/api/`. No native widgets (`<select>`, `<dialog>`, `<details>`, browser `confirm`/`alert`/`prompt`, `title` tooltips, native checkbox, radio, range, date, colour or file inputs) outside `ui/src/components/ui/`. Touched `ui/`? Run `just ui-check` once before committing. New pages are React; a classic page is changed only for fixes and keeps the vendored-library rule (small, pinned libraries such as uPlot, in `static/vendor.json`).
- Design tokens live in `DESIGN.md` and `ui/src/styles/tokens.css`, kept equal by a test.
- Strict CSP, unchanged (`script-src 'self'; style-src 'self'`): no inline script, no `eval`, no nonce, no library that adds a `<style>` element at run time (Base UI runs under `CSPProvider disableStyleElements`), no external fonts, scripts, or styles — everything is self-hosted and embedded (the one webfont, Manrope's Latin subset, is about 25 KB). Page weight must stay small.
- Cookie sessions with CSRF on every POST (the React UI sends `X-CSRF-Token` on every write, and no token is stored where JavaScript can read it); write actions available from day one (post, force-release, cancel).
- Must keep density: a redesign may not fit less on screen or add clicks.
- Light and dark themes via prefers-color-scheme.

## Brand Commitments

- Name: Axle (Agent eXchange & Lease), wordmark `axle` in lowercase; CLI `axl`.
- A HivePipe product line, endorsed "A Reyem Tech product" on the signed-out pages. The palette is HivePipe Navy (#10243B), Mist (#F3F5F8) and Signal Orange (#F66A3D); the logo is the Axle symbol, used unaltered.
- Signal Orange is the brand's, never state's: it appears only in the logo and the active tab. Links use its text-safe twin. State keeps its own red, green and amber.
- Manrope for headings, the system stack for body text, both self-hosted (no font from another origin).
- Explicitly unwanted: generic SaaS dashboard look (gradient glow, cards everywhere), hacker-terminal costume, heavy page weight, loss of density.

## Evidence on Hand

No real customer data, testimonials, or screenshots. Demo data is synthetic (seeded by a local script).

## Product Principles

1. State at a glance: presence, ownership, blocked and urgent work are readable from across the desk.
2. Density is a feature: every pixel serves status; no decorative chrome.
3. The claim is truth: visual weight follows authority (owner and lease over advisory presence).
4. Act in place: interventions happen where the state is shown, without navigation.
5. Light footprint: one binary, no external assets, fast first paint.
