# React web UI: design and migration plan

Epic `axl-e33fb271` · Status: **approved** (revision 3) · Step 0a is task `axl-55818473`.

This merges the base design (task `axl-bace8910`, 2027-01-01) with the revised plan
(2027-01-02, revision 3). It reopens decision F1 of `2026-12-11-ui-rework-design.md`, which
chose "htmx done properly" over an SPA: since then the operator API shipped
(`2026-12-23-public-operator-api-design.md`) and a React client already runs on it.

## Decisions

| # | Question | Decision |
|---|---|---|
| 1 | Go or no-go | **B**: an embedded React SPA, page by page, with a stop line |
| 2 | How far | **C**: decide at the stop line (step 10) whether the admin pages follow |
| 3 | Identity | **Under review (option C)**: the logo and typography come from the HivePipe branding; a parallel task (`axl-eefc3a89`) proposes the `DESIGN.md` changes. Until it lands, the UI builds on the current `DESIGN.md` tokens |
| 4 | Component library | **shadcn/ui on Base UI primitives, with Tailwind 4** (section 8); gluestack is out |
| 5 | Native widgets | **None outside `ui/src/components/ui/`** (revision 3, section 8) |
| 6 | Writes from the preview | **Opt-in**: read-only by default, `AXL_PREVIEW_WRITES=1` to act on real data (section 11) |

Sections 1, 2 and 4 to 7 and 9 are the base design, unchanged. Section 3 (rule text),
8 (component library and design system, replacing the base's "keep `app.css`"), 10
(tooling), 11 (preview), 12 (rollout), 13 (acceptance specs) and 14 (risks) are the
revised plan.

## 1. Goal and the limits of askama + htmx

**Goal.** One JSON API for everything the owner does, and a web UI that is a client of it, as
the phone app already is. Keep one binary, no CDN, strict CSP, and `DESIGN.md` / `PRODUCT.md`.

**What exists (origin/main at v0.4.5).**

| Thing | Size |
|---|---|
| `templates/` | 110 files, 6,734 lines. Largest: `task.html` 679, `process_metrics.html` 499, `_need_card.html` 374 |
| `src/ui/` | 54 files, 42,161 lines. Largest: `needs.rs` 5,259, `views.rs` 3,719, `settings.rs` 3,196, `actions.rs` 2,402, `task_page.rs` 2,245 |
| Hand-written JS in `static/` | 8 files, 2,812 lines: `app.js` 1,140, `picker.js` 640, `charts.js` 252, `timeline.js` 212, `chat.js` 210, `settings.js` 203, `queue.js` 135, `code.js` 20 |
| `static/app.css` | 2,299 lines, 130 KB |
| Vendored libraries (`static/vendor.json`) | htmx, htmx-ext-sse, htmx-ext-preload, uPlot, SortableJS, highlight.js, Manrope |
| htmx attributes | 282 in templates, 40 more built in Rust strings |
| UI routes (`src/ui/mod.rs`) | 180: 69 GET handlers, 117 POST handlers |
| UI tests (`tests/ui/`) | 51 files, 46,026 lines, 761 test functions; more in `tests/ui_*.rs` |
| Operator API (`src/http/operator/`) | 53 routes (17 GET, 36 POST), OpenAPI at `/v1/openapi.json` |

**What limits us.**

- **Every owner action is written twice.** A UI POST handler takes a form and returns HTML;
  the operator route takes JSON. 117 UI POST handlers stand beside 36 operator POSTs. The phone
  app lags the web UI wherever only the form handler exists.
- **24 GET routes exist only to feed htmx fragments** (`/ui/board/columns`, `/ui/home/panel`,
  `/ui/needs-you/rows`, `/ui/chat/{agent}/head`, `/ui/options/{kind}`, …). They are a private
  API with no schema.
- **We are growing a framework by hand.** `picker.js` (640 lines) is a combobox; `app.js`
  (1,140 lines) holds the palette, drafts, keyboard and CSRF catch-up. The chat plan
  (`plans/2026-12-19-chat.md`) rejected ready-made chat components because they need React.
- **State lives in the DOM.** `/ui/live` sends `session` / `reload` frames so pages holding a
  stale CSRF token or a draft can catch up (`src/ui/mod.rs`, `live`). The most interactive
  pages (Needs you, Task, Board, Queue drag order, Settings, Chat) carry the most such code.
- **Tests assert HTML strings**, so a markup change breaks tests that check a rule.

**What is not wrong.** The Dec 11 audit measured slow clicks as server work and wire size, and
that was fixed with htmx. React will not make pages faster. The case for it is one API, less
hand-written JS, and sharing patterns with the phone app.

## 2. Options

| | A. Keep askama + htmx | B. Vite SPA embedded in the binary | C. React islands | D. Separate Next.js app |
|---|---|---|---|---|
| What it is | Continue; close API gaps for the phone only | `ui/` built to static files, embedded like `static/`, served under `/ui`, page by page | React mounted into askama pages for pickers, chat, timeline | A second deployable, as HivePipe web |
| One binary, self-hosted | Yes | Yes | Yes | **No**: node server, second image, CORS or proxy |
| Build step | None | Yes (node at build time only) | Yes, same as B | Yes, plus a runtime |
| Double handlers end | No | Yes, per migrated page | No: the page is still askama | Yes |
| Rules to change | None | No-framework, no-build | Same as B | Same, plus deployment docs, chart, Homebrew |
| Cost | Lowest now; phone parity stays manual | Large: 6.7k template lines to port, 761 tests to re-home, two stacks during migration | Pays the build cost, keeps both rendering models for good | Largest; breaks `brew install axle` giving a working UI |
| Risk | Low | Medium; incremental with a kill switch | Medium; htmx swaps and React fight over the same DOM | High |

**Recommendation: B, with a stop line.** Migrate the daily-loop pages the operator API
already covers (Needs you, Backlog, Task, Chat, Home, Board). Then decide whether the admin
pages (Settings, Engine, Fleet, Tokens, Metrics) follow or stay askama.

- B is the only option that removes the double handlers and keeps one binary.
- C pays for the build step without removing either stack.
- D breaks the product's main promise.
- A is the right answer if the owner's reason is only consistency with HivePipe: the current
  UI works and was reworked a month ago.

## 3. Rule changes

> **Web UI** is moving from server-rendered askama templates (`templates/`, htmx, vendored in `static/`) to a React app in `ui/` (TypeScript strict, Vite, Tailwind 4, shadcn/ui components on Base UI), a client of the operator API. Both are embedded in the binary. Node is needed only at build time (`npm ci && npm run build` in `ui/`); `cargo build` works without it. No CDN: every script, style, font and image is served by the binary. Strict CSP is unchanged (`script-src 'self'; style-src 'self'`): no inline script, no `eval`, no nonce, and no library that adds a `<style>` element at run time (Base UI runs under `CSPProvider disableStyleElements`). Design tokens live in `DESIGN.md` and `ui/src/styles/tokens.css`, kept equal by a test. Pages compose components from `ui/src/components/`; a page never imports a primitive library or calls `fetch` itself. All API access goes through the generated client in `ui/src/api/`. No token is stored where JavaScript can read it; every write carries `X-CSRF-Token`. If you touched `ui/`, run `just ui-check` once before committing (format, lint, types, tests with coverage, duplication, build). New pages are React; a classic page is changed only for fixes and keeps the vendored-library rule (`static/vendor.json`).

`PRODUCT.md` line 30 gets the same change.

Revision 3 adds the **no native widgets** rule to the same bullet: no `<select>`, `<dialog>`,
`<details>`, `window.confirm`/`alert`/`prompt`, native `title` tooltips, or `<input
type=checkbox|radio|range|date|color|file>` outside `ui/src/components/ui/`. Use the
shadcn/Base UI equivalents there, and text inputs, textareas and buttons only through the
`Input`, `Textarea` and `Button` primitives. ESLint `no-restricted-syntax` enforces it.
`DESIGN.md` needs no rule change for 0a; `PAGE_CSP` in `src/ui/mod.rs` does not change.

## 4. Build and release

**Layout.** `ui/` holds `package.json`, `package-lock.json`, `vite.config.ts` and `src/`.
npm, not pnpm: `site/` and the phone app already use npm, and CI already has `setup-node`.

**Output.** Vite builds with stable names and no code splitting: `ui/dist/app.js` and
`ui/dist/app.css`. `src/ui/assets.rs` already hashes file contents into the URL and serves
them immutable, so it gains two `FILES` entries and no new crate (no rust-embed, no
include_dir). Revisit splitting only if the bundle passes about 300 KB gzipped.

**`cargo build` without node.** `ui/dist` is not committed. Parallel agent PRs would
conflict on a minified bundle every time.

- `build.rs` copies `ui/dist/app.{js,css}` into `OUT_DIR` when they exist.
- Otherwise it writes a stub that renders "React UI not built: run `npm run build` in `ui/`".
- `assets.rs` includes from `OUT_DIR`.
- With `AXL_REQUIRE_UI=1` a missing `ui/dist` is a build error. Release CI, Docker and
  crates packaging set it.
- The copy runs only with `CARGO_FEATURE_SERVER`, so the thin `axl` (`crates/axl`) never
  looks for `ui/dist`.

**Who runs node.** Contributors who touch `ui/`, and CI. Rust-only work needs no node: the
classic pages and every Rust test run against the stub.

| Pipeline | Change |
|---|---|
| `ci.yml` | New `ui` job: `npm ci`, typecheck, lint, vitest, build; uploads `ui/dist` for the Playwright job |
| release-plz | None. Conventional commits as now; a `feat` under `ui/` starts a release |
| dist (`release.yml`, hand-edited) | A build-setup step before `cargo build`: `setup-node`, `npm ci && npm run build`, `AXL_REQUIRE_UI=1`. Add it to the hand-edit list in `dist-workspace.toml`. The self-hosted `macmini` runner needs node |
| Homebrew, shell installer | None: both install dist's prebuilt archives |
| `Dockerfile` (source build) | A node stage that builds `ui/dist`, copied into the Rust builder |
| `Dockerfile.release`, runner image | None: they package released binaries |
| crates.io (`crates.yml`) | Build the UI before `cargo package`; add `/ui/dist/**` to `include` in `Cargo.toml` so the crate carries the built files and `cargo install axle-mcp` needs no node |
| Thin `axl` crate | None |
| Renovate | Add the npm manager for `ui/` |
| SBOM | cargo-cyclonedx does not see npm packages compiled into the bundle. Add an npm SBOM for `ui/` to the release, or state the gap in `docs/security.md` |

**Generated API types.** `openapi-typescript` from `/v1/openapi.json`, as the phone app does
(`mobile/api/axle-operator.ts`). Generate at build time from a snapshot the Rust tests keep
current; do not hand-write types.

## 5. Auth

**Recommendation: the existing UI session cookie plus CSRF. No bearer token in the browser.**

- The cookie is `Path=/ui; HttpOnly; SameSite=Strict`. The browser does not send it to
  `/v1/operator`, and operator routes read no cookie by design.
- Mount the same operator route table a second time at **`/ui/api/*`**, behind
  `require_session`. The session acts as `owner`. Writes need `X-CSRF-Token` equal to the
  session's token and a same-origin `Origin`: the check `src/embed/auth.rs` already makes
  for `Credential::Ambient`.
- `/v1/operator` stays bearer-only for phones and scripts. One table, two mounts, one
  OpenAPI document.
- The SPA shell (`index.html`) is still rendered by the server, with the CSRF token in a
  `<meta>` tag. No inline script is needed, and sign-in, logout and `ui_auth` modes (admin
  secret, trusted header, none with `AXL_ALLOWED_HOSTS`) work unchanged.
- History then records "you" for the web and "you, via <device>" for tokens, as today.

Rejected: a bearer token in `localStorage` or memory. Any XSS could read it, and it needs a
second sign-in flow. `2026-12-10-server-builder-embedding-design.md` (D1) rejected it for
the same reason.

**Same-origin only.** The SPA is served by the server it calls. No CORS headers are added.
The Vite dev server proxies `/ui` and `/v1` to `axl serve` on 127.0.0.1:7420, so development
is same-origin too.

## 6. API gap

"Exists" means an operator route serves it today. Admin APIs under `/v1/admin/*` and
`/v1/engine/*` exist but use other credentials; they need an operator-table entry.

| Page (route) | Data and actions | Exists | Missing |
|---|---|---|---|
| Needs you (`/ui/needs`) | Cards, snooze, restore, merge | `needs`, `needs/hide`, `needs/unhide`, task `merge*` | Source install and update approvals, stall redispatch and release, bulk done ack |
| Backlog (`/ui/backlog`) | List, start, plan, park, bulk | `tasks`, `start`, `plan-this`, `backlog`, `backlog/bulk` | Nothing known |
| Chat (`/ui/chat`) | Conversations, send | `chats`, `messages` | Agent list with unread state for the rail |
| Task (`/ui/tasks/{id}`) | Task, plan, thread, events, actions | `tasks/{id}`, `post`, `answer`, `plan/*`, `request/*`, `priority`, `cancel`, `ack`, `mark-done`, `reopen`, `wake`, `dispatch`, `merge*` | Children, timeline paging, link and unlink PR, advance stage, recheck, estimate, related and parent, add project, spec-change approve and reject, limit-continue cancel, auto-merge pause, checks, hand-off |
| Home (`/ui/`) | Attention, agents, recent | `needs`, `stats` | Live agents and sessions, recent activity |
| Board (`/ui/board`) | Columns, stage and shipping columns, cards | `tasks` (flat, paged), `autonomy` | A board view (columns and card state in one read) |
| Queue (`/ui/board/queue`) | Ordered queue, drag rank | None | Queue read, set rank |
| Projects (`/ui/projects`) | List, rename, hide, autonomy | `projects`, `rename`, `hidden`, `reprioritize`, `autonomy/*`, `released/off` | Project detail: knowledge findings and docs, delivery settings, hooks, task sources, standing jobs, adopt, move |
| Activity (`/ui/activity`) | Event feed, inbox | `inbox`, `inbox/{id}/archive` | Activity feed, dismiss |
| Usage (`/ui/usage`) | Totals, by project, charts | `usage` (total and by project) | Series for charts, if the page shows more than `Usage` returns |
| Settings (`/ui/settings*`) | Values, write, reset | `settings`, `settings/set`, `settings/reset`, `wake-pause` | Undo, preview, pending decisions, section save, GitHub credentials, context sources, config repo (the last three have admin APIs) |
| Tokens (`/ui/tokens`) | Machines, devices, pairing | `devices`, `devices/{id}/revoke` | Machine tokens, scope grants, host rename, connect, pair, enrollments |
| Connect, Move grant | Approve or deny a login or move | None | Lookup, approve, deny |
| Engine (`/ui/engine*`) | Health, activity, registry | `/v1/engine/*`, `/v1/admin/registry*` (other credentials) | Operator-table entries |
| Effects (`/ui/effects`) | Dead effects, retry | None | List, retry |
| Fleet, Runs (`/ui/fleet`, `/ui/runs/{id}`) | Nodes, credentials, runs | `dispatch-targets` only | Everything else |
| Metrics, Server health | Process metrics, health | `/v1/metrics`, `/v1/admin/info` (other credentials) | Operator-table entries |
| Search, palette, pickers | Search, option lists | `tasks?title=` | Search across kinds, option lists |
| Capabilities, Offers, Hand-offs | Forms and read pages | None | All |
| Login, logout | Session | Server-rendered | Stays server-rendered |
| Component gallery | Dev only | n/a | Dropped once its components are React |

Rule for closing a gap: add the route to the operator table and call the service the UI
handler already calls. The phone gets each one for free.

## 7. Live updates

`/ui/live` sends rendered HTML (`task-<id>` cards, `board`, `overview`, top-bar pulse) and
CSRF frames. The SPA uses the operator event stream instead, mounted at `/ui/api/events`
(cookie auth; a browser `EventSource` is same-origin and resends `Last-Event-ID` itself).

Events are hints (`axle.event/1`: ids and states, never text). The client invalidates
TanStack Query caches and re-reads, which is the server's own rule for events:

| Event | Invalidate |
|---|---|
| `task.changed` | that task, task lists, board, needs, stats |
| `message.created` | inbox, chats, that task's thread, stats, needs |
| `request.created`, `request.decided` | needs, that task |
| `settings.changed` | settings, autonomy |
| `delivery.health_changed` | needs, engine health |
| `reset`, or a reconnect | everything |

- Invalidations are batched (about 250 ms) so a burst costs one refetch per query.
- The top-bar counters come from `stats` and `needs`; there is no separate pulse.
- The stream rechecks the session and ends on logout; the client then goes to `/ui/login`.
- `/ui/live` stays until the last classic page is gone. During migration a tab holds one
  stream, whichever its page uses.
- Gap to close: check that every change a classic page reacts to has a public event. The
  pulse and autonomy pushes have none of their own today.

## 8. Component library and design system

This replaces the base design's decision 3A (keep `app.css`, no Tailwind).

### Component library: shadcn/ui on Base UI, with Tailwind 4

**gluestack does not fit.** Three findings:
- gluestack-ui v5 went stable on 2026-06-25 and deprecated Next.js and the universal (web) adapters to "focus entirely on native mobile". Its roadmap lists web as pending NativeWind v5 web support.
- HivePipe mobile does use it: `@gluestack-ui/core ^5.0.18`, `@gluestack-ui/utils ^5.0.6`, styled with **uniwind ^1.14.1** (not NativeWind) and `tailwind-variants`, on Expo 58 / RN 0.88 (`/Users/mariomeyer/code/HivePipe/mobile/package.json`). Its components are copy-in files built on `Pressable`/`Text`/`View` (`mobile/src/components/ui/button/index.tsx`), so on the web they need react-native-web.
- react-native-web creates its stylesheet in a `<style>` element at run time, and mobile's web provider renders an inline `<script>` (`mobile/src/components/ui/gluestack-ui-provider/index.web.tsx`). Both break `script-src 'self'; style-src 'self'`. Unverified: whether RNW accepts a style nonce; I found no documentation for one.

| | gluestack v5 | shadcn/ui (Base UI) | React Aria Components |
|---|---|---|---|
| Web status | Dropped in v5 | Base UI is shadcn's default since July 2026; Radix still supported | Maintained |
| Strict CSP | Needs RNW runtime styles | `CSPProvider disableStyleElements` (Base UI 1.6.0) stops its three `<style>` injections (ScrollArea, Select, PasswordField); no nonce needed | Unverified; no CSP docs found |
| Styling | uniwind classes | Tailwind 4, static CSS file | Tailwind 4, all styles hand-written |
| Accessibility | via react-aria | Good keyboard and ARIA | Best, including keyboard drag and drop (its drag and drop fails the CSP rule; see step 7 below) |
| Density | Touch sizes (`min-h-11`) | We own the files, so tokens set every size | Same |
| Shared with mobile | Components, in theory | Tokens, API types, query keys | Same |
| Matches HivePipe web | No | Yes (shadcn, Tailwind 4, lucide) | No |

**Recommendation: shadcn/ui with Base UI primitives and Tailwind 4.** It is the only option that is ready-made, CSP-clean without a nonce, and already the owner's convention on HivePipe web (`/Users/mariomeyer/code/ReyemTech/apps/HivePipe/components.json`, style "new-york", Radix). shadcn copies source into `ui/src/components/ui/`, so we restyle to Axle's look instead of inheriting "new-york".

CSP details:
- **No nonce.** `PAGE_CSP` in `src/ui/mod.rs` (line 1258) stays unchanged. A nonce scheme is feasible (the shell is server-rendered) but nothing needs it.
- **Inline style attributes.** Base UI docs say `style-src-attr` governs pre-rendered HTML, not styles set by client JavaScript. The app is client-rendered, so positioning styles on popovers are allowed. The Playwright CSP spec proves this per page.
- **Banned:** `sonner` (HivePipe web uses it; from memory it injects a `<style>` at import, unverified). Use Base UI Toast.
- **Tailwind 4** compiles to one static CSS file at build time.
- **Drag and drop** (Board, Queue): dnd-kit, chosen at step 7 (below).

### Drag and drop: dnd-kit (step 7)

A spike put a three-row sortable list of each candidate in the gallery and served the
build under `PAGE_CSP` (`vite preview`), checked in Chrome with a `securitypolicyviolation`
listener and a `MutationObserver` for added `<style>` nodes, then a keyboard drag. The
gallery's `@csp` Playwright spec (`ui/e2e/csp.spec.ts`) now repeats it for dnd-kit: a
keyboard drag and a "Move to…", with no violation.

| | `@dnd-kit/core` 6.3.1 + `sortable` 10.0.0 | `react-aria-components` 1.23.0 GridList dnd |
|---|---|---|
| (a) Strict CSP | Clean: no `<style>` added at load or during a drag, no violation. Moves go through the `style` prop (CSSOM), which `style-src 'self'` allows | Fails: adds `<style id="react-aria-pressable-style">` to `<head>` at load, and has no switch to turn it off |
| (b) Keyboard drag | Works: Space picks up, arrows move, Space drops (`KeyboardSensor` with `sortableKeyboardCoordinates`) | Documented, with a `slot="drag"` button per row; not exercised once (a) failed |
| (c) Touch, "Move to…" | Fits: sensors are opt-in, so the app uses `MouseSensor` and `KeyboardSensor` only and touch never drags. Every row has a "Move to…" menu (top, up, down, bottom) that posts `position` to `POST /v1/operator/queue/rank` | Long press drags on touch, with no per-pointer switch; a menu fits beside it |
| (d) Bundle, over the current app | +45 KB min, **+15 KB gzip** | +272 KB min, **+70 KB gzip** (it brings its own primitives beside Base UI) |
| (e) Announcements | A live region per drag ("Draggable item … was dropped over droppable area …"), with replaceable `announcements` and `screenReaderInstructions` to word them in Axle's terms | Localized announcements, the most thorough of the two |

**Choice: dnd-kit.** React Aria fails the CSP rule outright and costs more than four times
the bytes, for announcements dnd-kit lets us write ourselves. The gallery keeps dnd-kit's
demo ("Sortable (drag and drop)", `ui/src/dev/gallery/sortable.tsx`); a vitest test moves a
row through "Move to…" and asserts no `<style>` element exists. Before the Queue
page ships, word the announcements with positions ("now 2 of 5 in high priority", as
`QueueRanked` gives them).


### Design system

**Tokens.** `DESIGN.md` front matter (`colors`, `typography`, `rounded`, `spacing`; 481 lines) stays the source of truth.
- `ui/src/styles/tokens.css` holds the values as CSS variables, mapped in a Tailwind `@theme inline` block. Each colour is `light-dark(<light>, <dark>)`, and `color-scheme` picks the value: `light dark` on `:root` follows the system, `data-theme="light"` or `"dark"` on `<html>` forces the owner's choice. One declaration per token covers light, system-dark and owner-dark, with no duplicated dark block.
- A vitest test parses the `DESIGN.md` front matter and fails when a token differs from `tokens.css`.
- `tests/ui/contrast.rs` gains `tokens.css` as a second input, so AA text, 3:1 UI parts, blue focus ring and orange-only-for-logo-and-active-tab stay enforced.
- No shadows and 6px radius come from the theme, not per component.

**Layers**, each importing only from the one below (ESLint enforces it):
1. `ui/src/components/ui/`: shadcn primitives, restyled (Button, Dialog, Combobox, Tabs, Toast, Tooltip, Table).
2. `ui/src/components/patterns/`: Axle's named rules, once each: `StateLabel` (glyph plus required word), `ProjectPill`, `DataTable`, `RowList`, `EmptyState`, `ConfirmDialog`, `FormField`, `Composer`, `PageHead`, `TaskCard`, `Shell`.
3. `ui/src/pages/<page>/`: composition only.

**Catalog: a gallery route, not Storybook or Ladle.** `/ui/dev/gallery` renders every pattern in every state, in both themes. It replaces today's `/ui/components` (`AXL_UI_GALLERY=1`), costs no dependency, shows up in the owner's preview, and gives Playwright one page to run axe on.

**Redesign loop per screen:**
1. **Brief** (half a page, posted on the task): the job of the screen, what the current one gets wrong, density target, states.
2. **Preview URL** of the new screen on real data (section 11).
3. **Owner feedback** on the task thread.
4. **Build to done**: tests, then the `DESIGN.md` update in the same PR.

`DESIGN.md` updates: a changed rule or new component edits its section and the component table, whose "Where" column moves to `ui/src/components/...`. The "a page composes components" rule carries over; the ESLint layer rule replaces `tests/ui/lint.rs` for React pages. `PRODUCT.md` line 32 ("a redesign may not fit less on screen or add clicks") stays binding on every rework.


### DRY and shared code

- **One API client.** `openapi-typescript` (mobile pins `^7.13.0`) generates `ui/src/api/schema.ts` from a snapshot that a Rust test keeps equal to `/v1/openapi.json`. `openapi-fetch` wraps it in `ui/src/api/client.ts`, the only file allowed to call `fetch`. It adds `X-CSRF-Token` from the shell's `<meta>` when present.
- **Query hooks per resource** in `ui/src/api/<resource>.ts` (`useTasks`, `useNeeds`, `useStartTask`) on TanStack Query 5 (mobile `^5.108.10`). One `queryKeys.ts` and one event-to-invalidation map.
- **Shared patterns:** the list under "Design system" above, plus one `useMutationToast` so success, error and 409-stale handling are written once.
- **Guards:**
  - ESLint `no-restricted-imports` and `no-restricted-globals`: pages may not import `@base-ui/*` or `components/ui/*` internals, and may not call `fetch`.
  - `jscpd` over `ui/src` in CI, failing above a small threshold (start at 1%; unverified current version).
  - A 500-line file limit, copied from HivePipe's `scripts/check-file-line-limits.mjs`.
- **Shared web and mobile package: out of scope.** What is cheaply shareable is the OpenAPI snapshot, which mobile already copies (`mobile/api/axle-operator.openapi.json`). Revisit at the stop line.


### No native widgets (revision 3)

Native controls look and behave differently in every browser and cannot carry the tokens,
the density or the keyboard rules. Outside `ui/src/components/ui/` the app uses no
`<select>`, `<dialog>`, `<details>`, `window.confirm`/`alert`/`prompt`, native `title`
tooltips or `<input type=checkbox|radio|range|date|color|file>`, and renders text inputs,
textareas and buttons only through the `Input`, `Textarea` and `Button` primitives. The
equivalents are Select, Combobox, Dialog, AlertDialog (and `ConfirmDialog`), Sheet,
Collapsible, Tooltip, Checkbox, RadioGroup, Switch and Toast. ESLint
`no-restricted-syntax` enforces it.

## 9. Testing

- **Rules move down, not across.** Most `tests/ui` tests check a rule through HTML. When a
  page migrates, each of its tests becomes one of: an operator API test (status, JSON,
  stale guards), already covered by a service or store test (delete), or a view detail
  (vitest component test). None is ported as an HTML assertion.
- **API contract.** The OpenAPI document is the contract. A Rust test pins the snapshot the
  TypeScript types are generated from, so a changed answer fails CI on both sides.
- **vitest + Testing Library** for components and the event-to-invalidation map. Fast, no
  browser.
- **Playwright, small.** One smoke per migrated page against `axl serve` on SQLite with the
  seed: it loads, the main action works, axe finds nothing, and the CSP report is empty.
  Chromium only.
- **Kept as Rust tests:** `auth.rs`, `session.rs`, `compression.rs`, `contrast.rs`,
  `brand.rs`, and `lint.rs` while classic pages exist.
- **CI cost (estimate, not measured).** The `ui` job about 2–3 minutes; Playwright about
  3–5 minutes with a cached browser. Both run beside the eight nextest shards, so wall time
  should not grow. The `ui` test binary shrinks as pages go.

## 10. Tooling

**ESLint 9 and Prettier 3, not Biome.** HivePipe web already uses them (`eslint.config.mjs`, `.prettierrc`), `jsx-a11y` is required here, and `prettier-plugin-tailwindcss` sorts classes.

| Area | Choice |
|---|---|
| TypeScript | `strict`, `noUncheckedIndexedAccess`, `exactOptionalPropertyTypes`; `tsc --noEmit` |
| ESLint | flat config: typescript-eslint strict type-checked, react-hooks, jsx-a11y (strict), `no-explicit-any: error` (as HivePipe), the layer and `fetch` rules |
| Prettier | HivePipe's `.prettierrc` verbatim: `semi`, double quotes, `trailingComma: es5`, `printWidth: 100`, tailwind plugin |
| Unit | vitest 4, Testing Library, jsdom, `user-event` (HivePipe versions) |
| Coverage | v8; thresholds 90 statements, lines and functions, 85 branches on `components/`, `api/`, `lib/`. HivePipe uses 95/95/95/90; pages are covered by Playwright instead |
| End to end | Playwright, Chromium, `@axe-core/playwright`: one smoke per page against `axl serve` on SQLite with the seed, asserting zero axe violations and zero CSP violations. Also axe on the gallery in both themes |
| Node | `ui/.nvmrc` = 22, as `site/.nvmrc` and HivePipe. npm with `package-lock.json` and `npm ci` |

**One command.** `ui/package.json` script `check` = format check, lint, typecheck, vitest with coverage, jscpd, line limit, build. New `justfile` recipes (today it has only `lint` and two cache recipes):

```
ui-check:    cd ui && npm ci && npm run check
ui-preview:  cd ui && npm ci && npm run build && npx vite preview --host 127.0.0.1 --port 4173 --strictPort
ui-dev:      cd ui && npm ci && npx vite --host 127.0.0.1 --port 5173
```

**CI.** New `ui` job in `.github/workflows/ci.yml`: `setup-node` from `ui/.nvmrc`, `just ui-check`, upload `ui/dist`. New `ui-e2e` job runs Playwright. Both are gated by a new `ui` output in `scripts/ci/affected-tests.sh` (and its `.test.sh`) and added to `ci-ok`'s `needs`.

**Pre-commit.** The repo has no git hooks and `AGENTS.md` says to run `just lint` once at the end. Keep that shape: "if you touched `ui/`, run `just ui-check` once before committing". No `simple-git-hooks`; agents work in worktrees and CI is the gate.

## 11. Live preview against production, from step 0a

**One API base, no branching in app code.** The OpenAPI paths are `/v1/operator/...`, so the client uses base `/ui/api` and typed paths as generated. Requests go to `/ui/api/v1/operator/needs`.
- Embedded: the server mounts the operator table under `/ui/api` behind the session cookie. This refines the earlier draft's `/ui/api/*`.
- Preview: Vite's proxy rewrites `/ui/api` away, forwards to production and adds the bearer.
- The event stream is `/ui/api/v1/operator/events` both ways (`op!(SSE "/operator/events", Teammate ...)` in `src/http/operator/mod.rs` line 144).

**Proxy** (`ui/vite.config.ts`, the same block under `server.proxy` and `preview.proxy`):
- target `AXL_PREVIEW_TARGET` (default `https://axle.cac-1.reyem.tech`), `changeOrigin: true`, rewrite strips `/ui/api`.
- On each request: set `Authorization: Bearer $AXL_PREVIEW_TOKEN`; delete `Origin` and `Cookie`; answer 405 to anything but GET and HEAD unless `AXL_PREVIEW_WRITES=1`.
- Env comes from `loadEnv(mode, process.env.AXL_PREVIEW_ENV_DIR ?? __dirname, "AXL_")`, so every worktree can read one file. Vite only exposes `VITE_`-prefixed variables to the bundle, so the token never reaches the browser.
- `preview.headers` sets the exact `PAGE_CSP` string, so the owner's preview runs the built bundle under the production policy. `vite dev` injects `<style>` for hot reload and cannot hold the CSP; it is for the builder only.
- Add `ui/.env.local` and `ui/dist` to `.gitignore`; today only `.env` is ignored.

**CORS and Origin: nothing breaks.** There is no CORS layer in `src/`. The Origin and CSRF check in `src/embed/auth.rs` (lines 407–428) applies only to `Credential::Ambient`; a bearer skips it. The `AXL_ALLOWED_HOSTS` check covers UI routes only and `changeOrigin` sends the right `Host` anyway. The stream rechecks its token every 30 s and resumes on `Last-Event-ID`, which the proxy passes through.

**Owner steps to mint the token.** There is no CLI command for an operator token (nothing in `src/cli/login.rs`); it is the device login from `docs/http-api.md`:

```
S=https://axle.cac-1.reyem.tech
curl -s $S/v1/login/start -H 'Content-Type: application/json' -d '{"host":"ui-preview","purpose":"operator"}'
# open the verify_url it prints (/ui/connect), check the user_code, choose role "device", approve
curl -s $S/v1/login/poll -H 'Content-Type: application/json' -d '{"device_code":"<device_code>","purpose":"operator"}'
mkdir -p ~/.config/axle/ui-preview && printf 'AXL_PREVIEW_TOKEN=%s\n' '<token>' > ~/.config/axle/ui-preview/.env.local && chmod 600 ~/.config/axle/ui-preview/.env.local
```

- Poll no faster than every 7 seconds; the token is returned once.
- Role `device` is needed because `GET /operator/chats` and `dispatch-targets` require it. Every other GET accepts `teammate`. Until the Chat step, a `teammate` token makes the preview read-only on the server side too.
- Revoke on the Tokens page when the epic ends.

**How the owner sees each step.** On the MacMini, bound to loopback and published to the tailnet only:

```
export AXL_PREVIEW_ENV_DIR=~/.config/axle/ui-preview
tmux kill-session -t axle-ui 2>/dev/null; tmux new -d -s axle-ui -c <step worktree> 'just ui-preview'
tailscale serve --bg --https=8443 http://127.0.0.1:4173      # once
```

- The owner opens `https://<macmini>.<tailnet>.ts.net:8443/ui/` from any device. Unverified: the MacMini's tailnet name and that `tailscale serve` is enabled for the tailnet.
- The builder runs the first two lines after each step and posts the URL plus the pages to look at on the task.
- In preview the shell is Vite's `index.html`: no CSRF meta, and a theme and density switch in the gallery stands in for the server-set attributes.

## 12. Revised rollout

Every page step is: UX brief, preview, owner feedback, build, `DESIGN.md` update. Sizes include that loop.

| # | Step | Size |
|---|---|---|
| 0a | `ui/` scaffold; ESLint, Prettier, vitest, jscpd, `just ui-check`, CI `ui` job; preview proxy and `just ui-preview`; `tokens.css` with the `DESIGN.md` sync test; primitives and first patterns; gallery route; generated client; the new rule text. No Rust change except the OpenAPI snapshot test | L |
| 0b | `build.rs` stub and `AXL_REQUIRE_UI`, two `assets.rs` entries, `/ui/api` cookie mount with CSRF and Origin checks, server-rendered shell, release and Docker build steps, Playwright job, **Usage** as first page (reworked, read-only) | L |
| 1 | Shell rework: top bar, scope picker, counters, theme and density, event stream with invalidation, palette | L |
| 2 | Chat | M |
| 3 | Backlog, with bulk | M |
| 4 | Needs you: missing approvals and stall actions, then the page | L |
| 5 | Task page API gaps | M |
| 6 | Task page | XL |
| 7 | Board view endpoint, queue rank, drag-and-drop choice | M |
| 8 | Board and Queue | L |
| 9 | Home | M |
| 10 | **Stop line** (approved 2C): owner decides on the admin pages | XS |

The owner can review 0a fully in the preview before any Rust lands, since the preview needs no embedding. Classic-page removal (all of: shipped two releases, every action has an operator route and API test, its Playwright smoke passes, `docs/web-ui.md` describes it, no open regression), the kill switch (`AXL_UI_REACT=off`, or `?classic=1` for one request) and the section 6 API gap table are unchanged from the base design.

## 13. Acceptance specs

Each runs from the repo root and exits 0.

1. `just ui-check`
2. `cd ui && npm run build && ! grep -rE "axl_[A-Za-z0-9]{16,}|sonner|react-native" dist/`
3. `cd ui && npx playwright test --grep "@csp|@axe"`
4. `cd ui && npx vitest run src/styles/tokens.test.ts src/api/client.test.ts`
5. `cd ui && npx vitest run preview-proxy.test.ts`
6. `AXL_REQUIRE_UI=1 cargo build --features server && cargo nextest run -E 'test(openapi_snapshot) | test(ui_api_mount)'`

Spec 3 covers zero CSP violations and zero axe violations on every migrated page and the gallery. Spec 5 covers: POST answers 405 without `AXL_PREVIEW_WRITES=1`, the bearer is added, `Origin` and `Cookie` are removed. The test names and the `server` feature name in spec 6 are proposals to confirm when written.

## 14. Risks and owner questions

**Risks.**
- **The preview server acts as the owner.** Anyone on the tailnet who reaches port 8443 reads production data, and writes when `AXL_PREVIEW_WRITES=1`. Loopback bind plus `tailscale serve` limits it to the tailnet; the token should be revoked when the epic ends.
- **CSP claims are from documentation, not a run.** Base UI's client-set style attributes, the drag-and-drop library and the `sonner` ban are unproven until spec 3 exists. That is why it lands in 0a and 0b.
- **Redesign on top of migration doubles the review load** on the owner, and the two stacks will look different until the last daily-loop page moves. The shell step (1) is the point where the mismatch is most visible.

**Questions** (answered: 1B, 2 is under review as option C, see Decisions; 3 is open).
1. **Writes from the preview.** A. Read-only always; writes are tested only against a local `axl serve`. B. Read-only by default, `AXL_PREVIEW_WRITES=1` when the owner wants to try an action on real data. (Recommended: B.)
2. **How far the redesign may go.** A. Keep Axle's identity in `DESIGN.md` (signal aspects, track rules, no shadows, density) and rework layout and flows. B. Open the identity too, with a new `DESIGN.md` first. (Recommended: A; it keeps the contrast tests and the brand.)
3. **Look during migration.** A. Accept that classic and React pages differ until each moves. B. Also restyle `static/app.css` to the new tokens after step 1, at extra cost. (Recommended: A.)

## Critical files for implementation

- `/Users/mariomeyer/code/ReyemTech/ai/agent-coordination/src/ui/mod.rs` (`PAGE_CSP`, session cookie, shell route)
- `/Users/mariomeyer/code/ReyemTech/ai/agent-coordination/src/http/operator/mod.rs` (route table to mount under `/ui/api`, OpenAPI)
- `/Users/mariomeyer/code/ReyemTech/ai/agent-coordination/src/embed/auth.rs` (ambient CSRF and Origin check)
- `/Users/mariomeyer/code/ReyemTech/ai/agent-coordination/DESIGN.md` (token source, component table)
- `/Users/mariomeyer/code/ReyemTech/ai/agent-coordination/.github/workflows/ci.yml` with `scripts/ci/affected-tests.sh` and `justfile`

Reference only: `/Users/mariomeyer/code/ReyemTech/apps/HivePipe/{eslint.config.mjs,.prettierrc,vitest.config.ts,scripts/check-file-line-limits.mjs}` and `/Users/mariomeyer/code/HivePipe/mobile/{package.json,global.css}`.

Sources: [gluestack-ui v5 stable release](https://gluestack.io/blogs/gluestack-ui-v5-stable-release), [gluestack-ui v5 alpha release](https://gluestack.io/blogs/gluestack-ui-v5-alpha-release), [Base UI CSP Provider](https://base-ui.com/react/utils/csp-provider), [shadcn changelog: Base UI default, July 2026](https://ui.shadcn.com/docs/changelog/2026-07-base-ui-default), [shadcn changelog: Base UI, January 2026](https://ui.shadcn.com/docs/changelog/2026-01-base-ui).

Not checked: exact current versions of Vite, Base UI beyond 1.6.0, Playwright, jscpd and openapi-fetch (pin at latest in 0a); whether react-native-web or React Aria Components pass the CSP; the MacMini's tailnet name; node on the self-hosted `macmini` runner. No prototype was run, so every CSP statement rests on documentation until spec 3 passes.
