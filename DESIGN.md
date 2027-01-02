---
name: axle
description: Block signalling control room for a fleet of coding agents; state is read from signal aspects, track rules and labelled cards.
colors:
  ground: "#f3f5f8"
  surface: "#ffffff"
  surface-2: "#e6eaf0"
  band: "#e6eaf0"
  card: "#ffffff"
  card-border: "#d3d9e1"
  ink: "#10243b"
  muted: "#4f5d6e"
  rule: "#cdd4dd"
  rule-strong: "#7a8797"
  accent-text: "#b5441b"
  brand-orange: "#f66a3d"
  focus: "#1f5fd1"
  selection: "#c8d6f2"
  danger: "#b11a2e"
  danger-soft: "#f8dee0"
  danger-border: "#e3a5ac"
  ok: "#1b6e40"
  warn: "#835400"
  warn-soft: "#f5e8c8"
  sig-red: "#d7263d"
  sig-green: "#258a52"
  sig-amber: "#b07800"
  bar: "#10243b"
  bar-text: "#f3f5f8"
  bar-muted: "#a9b6c6"
  bar-field: "#1b3350"
  bar-rule: "#2e4763"
  line-1: "#2d63c8"
  line-2: "#7b4cc2"
  line-3: "#0b7b7b"
  line-4: "#86602f"
  line-5: "#b23c88"
  line-6: "#4e6478"
  ground-dark: "#0a1726"
  surface-dark: "#10243b"
  surface-2-dark: "#0e1f33"
  band-dark: "#0e1f33"
  card-dark: "#162c45"
  card-border-dark: "#2a4463"
  ink-dark: "#f3f5f8"
  muted-dark: "#9aa8b8"
  rule-dark: "#233b57"
  rule-strong-dark: "#6a819c"
  accent-text-dark: "#ff8a5c"
  brand-orange-dark: "#f66a3d"
  focus-dark: "#7aa7ff"
  selection-dark: "#2f4a7a"
  danger-dark: "#ff6b78"
  danger-soft-dark: "#3a1d27"
  danger-border-dark: "#7a2f3c"
  ok-dark: "#4cc487"
  warn-dark: "#f0a202"
  warn-soft-dark: "#2f2a18"
  sig-red-dark: "#e8475a"
  sig-green-dark: "#3bb273"
  sig-amber-dark: "#f0a202"
  bar-dark: "#071320"
  line-1-dark: "#6e9bf0"
  line-2-dark: "#a884e8"
  line-3-dark: "#3dbdb8"
  line-4-dark: "#c4a27e"
  line-5-dark: "#e07ab9"
  line-6-dark: "#8fa3b6"
  heat-0: "#e6eaf0"
  heat-1: "#b4bfcc"
  heat-2: "#7f8ea2"
  heat-3: "#45597a"
  heat-4: "#10243b"
  heat-0-dark: "#24405f"
  heat-1-dark: "#3a5a80"
  heat-2-dark: "#5f7ea3"
  heat-3-dark: "#9aaec6"
  heat-4-dark: "#f3f5f8"
  chart-1: "#00739c"
  chart-2: "#66730a"
  chart-3: "#8c3aa0"
  chart-4: "#7a1f4d"
  chart-5: "#157a5a"
  chart-6: "#4b47c4"
  chart-1-dark: "#4fc3f0"
  chart-2-dark: "#b8c64a"
  chart-3-dark: "#d08ae6"
  chart-4-dark: "#f5a8c8"
  chart-5-dark: "#4fd0a0"
  chart-6-dark: "#a09ef5"
  overlay: "#ffffff"
  overlay-dark: "#1b3350"
typography:
  page-title:
    fontFamily: "Manrope, system-ui, -apple-system, Segoe UI, Roboto, sans-serif"
    fontSize: "22px"
    fontWeight: 600
    lineHeight: 1.25
    letterSpacing: "-0.01em"
  page-title-list:
    fontFamily: "Manrope, system-ui, -apple-system, Segoe UI, Roboto, sans-serif"
    fontSize: "20px"
    fontWeight: 600
    lineHeight: 1.45
  headline:
    fontFamily: "Manrope, system-ui, -apple-system, Segoe UI, Roboto, sans-serif"
    fontSize: "18px"
    fontWeight: 600
    lineHeight: 1.3
  emphasis:
    fontFamily: "Manrope, system-ui, -apple-system, Segoe UI, Roboto, sans-serif"
    fontSize: "15px"
    fontWeight: 700
    lineHeight: 1.45
  title:
    fontFamily: "system-ui, -apple-system, Segoe UI, Roboto, sans-serif"
    fontSize: "14px"
    fontWeight: 600
    lineHeight: 1.35
  body:
    fontFamily: "system-ui, -apple-system, Segoe UI, Roboto, sans-serif"
    fontSize: "14px"
    fontWeight: 400
    lineHeight: 1.45
  meta:
    fontFamily: "system-ui, -apple-system, Segoe UI, Roboto, sans-serif"
    fontSize: "12.5px"
    fontWeight: 400
    lineHeight: 1.45
  label:
    fontFamily: "system-ui, -apple-system, Segoe UI, Roboto, sans-serif"
    fontSize: "12.5px"
    fontWeight: 700
    letterSpacing: "0.05em"
  mono:
    fontFamily: "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"
    fontSize: "12px"
    fontWeight: 400
    lineHeight: 1.45
rounded:
  hairline: "1px"
  sm: "4px"
  md: "4px"
  lg: "6px"
  full: "50%"
elevation:
  overlay: "0 6px 20px rgb(16 36 59 / 0.14), 0 1px 3px rgb(16 36 59 / 0.10)"
  overlay-dark: "0 6px 20px rgb(0 0 0 / 0.40)"
motion:
  fast: "120ms cubic-bezier(0.2, 0, 0, 1)"
  state: "1200ms ease-out"
spacing:
  xs: "4px"
  sm: "8px"
  md: "12px"
  lg: "16px"
  xl: "24px"
components:
  card:
    backgroundColor: "{colors.card}"
    textColor: "{colors.ink}"
    rounded: "{rounded.lg}"
    padding: "10px 12px"
  button-key:
    backgroundColor: "{colors.card}"
    textColor: "{colors.ink}"
    rounded: "{rounded.md}"
    padding: "0 12px"
    height: "30px"
  card-blocked:
    backgroundColor: "{colors.danger-soft}"
    textColor: "{colors.ink}"
    rounded: "{rounded.lg}"
    padding: "10px 12px"
  column:
    backgroundColor: "{colors.band}"
    textColor: "{colors.ink}"
    rounded: "{rounded.lg}"
  column-head:
    height: "40px"
    padding: "0 12px"
    typography: "{typography.label}"
  button-primary:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.ground}"
    rounded: "{rounded.md}"
    padding: "0 12px"
    height: "30px"
  button-primary-hover:
    backgroundColor: "{colors.muted}"
  button-secondary:
    backgroundColor: "{colors.card}"
    textColor: "{colors.ink}"
    rounded: "{rounded.md}"
    padding: "0 12px"
    height: "30px"
  button-danger:
    backgroundColor: "{colors.danger-soft}"
    textColor: "{colors.danger}"
    rounded: "{rounded.md}"
    padding: "0 12px"
    height: "30px"
  input:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.ink}"
    rounded: "{rounded.sm}"
    padding: "5px 9px"
    height: "30px"
  topbar:
    backgroundColor: "{colors.bar}"
    textColor: "{colors.bar-text}"
    height: "44px"
    padding: "0 16px"
  panel:
    backgroundColor: "{colors.card}"
    textColor: "{colors.ink}"
    rounded: "{rounded.lg}"
    padding: "12px 14px 14px"
---

# Design System: axle

> Identity review approved 2027-01-02 (`axl-eefc3a89`,
> `docs/superpowers/specs/2027-01-02-visual-identity-review.md`). The overlay elevation,
> motion tokens, icons beside words, the 4px `rounded.sm` and The State-Driven Actions Rule
> apply to the React UI. The server-rendered UI (`static/app.css`) keeps its 3px corners,
> flat overlays, no icons and no motion until the React pages replace it.

## Overview

**Creative North Star: "Block Signalling"**

Axle reads like a railway signal box. Every project is a line with its own colour. Every task is a block on that line. The lease on a claim is the occupancy of the block, and a small set of signal aspects (ring, half, square, centred ring, filled) says what state each block is in. It is a control room kept on a second screen all day, so the system favours state that can be read from across the desk over anything decorative.

The first build was pure hairlines and read as too minimal and hard to scan. The shipped system keeps the signalling grammar but adds structure: columns are tinted bands, tasks are bordered cards, actions are labelled buttons, and every glyph has a text label beside it. These additions are deliberate rules, not drift. Density is still protected: cards are compact (10px/12px padding, 12.5px meta) and no surface carries chrome that does not report state.

**Key Characteristics:**
- HivePipe Mist ground and Navy ink; saturated colour is reserved for state and for project lines. Signal Orange is the brand's, and appears only in the logo and the active tab.
- Three signal hues (red, green, amber), each with a text-safe twin for type.
- Flat pages: depth is tonal (ground, band, card) plus 1px borders. Only layers that float over content (popover, menu, dialog, toast) carry the one `overlay` elevation.
- Tabular numerals everywhere; monospace for agent ids, leases and keys.
- Manrope (self-hosted, embedded) for page titles, headlines and emphasis; the system stack for body text (strict CSP, no external assets).
- Light and dark themes via `prefers-color-scheme`, same roles in both.

## Colors

The HivePipe palette: a cool Mist field with Navy ink, Signal Orange kept to the brand marks, three signal hues that mean state, and six project line colours that mean identity.

### Primary
- **HivePipe Navy** (#10243b light; the dark theme grounds in deeper navies #0a1726, #0e1f33 and #162c45 with Mist #f3f5f8 as its ink): body text, primary buttons, column header rules, focus-adjacent selection outline, and the top bar (#10243b light, #071320 dark).
- **Mist** (#f3f5f8): the light ground, and the ink of the dark theme and the top bar.
- **Signal Orange** (#f66a3d, both themes, `--brand-orange`): the logo's accent and the active tab's underline on the navy top bar. Nothing else. It fails 3:1 on the light ground, so it is never text and never a focus ring.
- **Accent Text** (#b5441b light, #ff8a5c dark, `--brand-accent-text`, which `--accent` repeats): Signal Orange's text-safe twin, for links and the `PR #123` link, the places the design already gave an accent. It meets 4.5:1 on the ground, card and band in both themes.

### Secondary (signal aspects, state only)
- **Occupied Red** (#d7263d light, #e8475a dark): claimed, blocked and urgent glyphs, the occupancy bar of a lease. A crimson, kept apart from Signal Orange.
- **Clear Green** (#258a52 light, #3bb273 dark): done and live glyphs.
- **Caution Amber** (#b07800 light, #f0a202 dark): review, high importance, stale presence, low lease.
- **Text-safe twins**: Danger (#b11a2e / #ff6b78), OK (#1b6e40 / #4cc487) and Warn (#835400 / #f0a202) carry the same meaning in text, because the glyph hues fail contrast as type on the light ground.

### Tertiary (project lines)
- Six line hues, `line-1` to `line-6` (blue #2d63c8, violet #7b4cc2, teal #0b7b7b, brown #86602f, magenta #b23c88, slate #4e6478), each lightened in dark mode (brown becomes tan #c4a27e, away from Signal Orange). A neutral `line-0` (#7a8797) is the fallback. A project keeps one line colour everywhere.

### Neutral
- **Ground** (#f3f5f8 Mist / #0a1726): page background.
- **Band** (#e6eaf0 / #0e1f33): column background; also hover wash.
- **Card** (#ffffff / #162c45) with **Card Border** (#d3d9e1 / #2a4463): task cards, panels, counters, reader, lists.
- **Surface** (#ffffff / #10243b): form fields. **Surface 2** (#e6eaf0 / #0e1f33): hover on secondary controls.
- **Muted** (#4f5d6e / #9aa8b8): meta text. **Rule** (#cdd4dd / #233b57) and **Rule Strong** (#7a8797 / #6a819c, at least 3:1 on the card): row dividers and control borders.
- **Bar** (#10243b Navy / #071320): the top bar stays navy in both themes, with its own text, field and rule tokens.
- **Focus** (#1f5fd1 / #7aa7ff): focus rings only. It stays blue: Signal Orange fails 3:1 on Mist.
- **Heat** (`heat-0` to `heat-4`): a five-step navy ramp from Band to Navy (light #e6eaf0 → #10243b, dark #24405f → #f3f5f8) for the Usage heatmap's levels. It measures amount, like the ink share bars; it never means state or project.
- **Overlay** (#ffffff / #1b3350): the surface of popovers, menus, combobox lists, tooltips, dialogs and toasts, with a Rule Strong border and the `overlay` elevation. In dark mode it is one tonal step above the card (the top bar's field tone), because a shadow barely reads on navy; text, muted, the text-safe twins, accent text and focus all meet 4.5:1 on it (ink 11.75, muted 5.30, danger 4.66) and Rule Strong 3.20:1.
- **Chart series** (`chart-1` to `chart-6`): six hues for the series of a Metrics chart, apart from the project lines and the signal hues: cyan #00739c, olive #66730a, plum #8c3aa0, wine #7a1f4d, sea green #157a5a and indigo #4b47c4, each lightened in dark mode (#4fc3f0, #b8c64a, #d08ae6, a pale rose #f5a8c8, #4fd0a0, #a09ef5). Against the card they measure 5.3, 5.2, 6.5, 9.9, 5.3 and 7.0 to 1 in light, and 7.0, 7.6, 5.7, 7.6, 7.3 and 5.9 to 1 in dark. See The Series Keep Their Words Rule.

`tests/ui/contrast.rs` reads these tokens from `static/app.css` and holds them to WCAG AA in the light, system dark and owner dark themes: 4.5:1 for text, muted, accent text and the text-safe twins on the ground, card and band; 3:1 for Rule Strong on the card, the focus ring on the ground and the orange tab underline on the bar. It also checks that the two dark blocks carry the same tokens.

### React roles
`ui/src/styles/tokens.css` maps shadcn's role names onto these tokens, so primitives restyle without new colours: `background`/`foreground` = ground/ink, `card` = card, `popover` = overlay, `primary`/`primary-foreground` = ink/ground, `secondary` = card, `muted`/`muted-foreground` = band/muted, `accent` (shadcn's hover wash, not Axle's accent text) = surface-2, `destructive` = danger, `border` = card-border, `input` = rule-strong, `ring` = focus. Links keep `accent-text`.

### Named Rules
**The Signal Is State Rule.** Red, green and amber appear only to report state. Never use them for decoration, branding, or button fills (the one exception is the danger button's soft red, which marks a destructive act).

**The Orange Is Brand Rule.** Signal Orange (`--brand-orange`) belongs to the logo and to the active tab's underline on the navy top bar, nowhere else. It never reports state, never fills a button or chip, and is never text: text in the brand's hue uses `--brand-accent-text`, and only where the design already has an accent (links). `tests/ui/contrast.rs` fails any other use of `var(--brand-orange)`.

**The Line Is Identity Rule.** Project line colours mark which project something belongs to, as a short swatch or a track rule. They never mean state, and are never used as fills for cards.

**The Series Keep Their Words Rule.** A chart with more than one series colours them from the chart palette (`chart-1` to `chart-6`), plus Occupied Red for blocked or failed and Clear Green for merged (states, so The Signal Is State Rule holds), Muted for "other" and Text (the ink) for `chore`, so no two merge types share a colour. A category keeps one colour on every chart: agents working or claimed is `chart-1`, in review `chart-2`, plan approval `chart-3`, blocked on you `chart-4`, delivering `chart-5` (merged and waiting for release too, the tail of delivering), ready to merge `chart-6`; p50 is `chart-1` and p90 `chart-6`. Every coloured series carries words: a legend names each series beside its swatch, lines are labelled at their ends, the chart's `aria-label` says every value, and a folded "Weekly numbers" table repeats them for reading without the script. Each series colour is at least 3:1 on the card and the ground in every theme, and never a project line colour (`tests/ui/contrast.rs`). Series that touch (neighbours in a chart's series, and any series beside red) are at least CIE76 ΔE 32 apart in every theme, so `chart-4` never reads as red (`series_that_touch_are_told_apart` in `tests/ui/process_metrics.rs`).

**The Never Glyph Or Colour Alone Rule.** Every state glyph or hue is paired with a visible text label next to it (status word, "live"/"stale", "N blocked", "Held by", "lease 12m"). A glyph or colour by itself is a defect; a screen-reader-only label does not count for sighted reading.

## Typography

**Display Font:** Manrope (`--font-display`), the brand's geometric sans, for the page-title, headline and emphasis styles only (page heads, the task title, the reader subject, the wordmark, overview counter values, Metrics tile values, dialog titles). It is the Latin subset of the variable font (weights 200 to 800), SIL OFL 1.1, vendored by `scripts/vendor-static.sh` into `static/fonts/` and served from the binary under a hashed URL with `font-display: swap`; nothing loads from another origin.
**Body Font:** system-ui stack (`system-ui, -apple-system, "Segoe UI", Roboto, sans-serif`)
**Mono Font:** `ui-monospace, SFMono-Regular, Menlo, Consolas, monospace`

**Character:** Plain, native and legible at a glance. Body text is one family at one dominant size, differentiated by weight, case and the mono face rather than by scale; Manrope marks only the few headings.

### Hierarchy
- **Page title** (600, 22px, 1.25, -0.01em): task page headline. **Page title, list** (600, 20px): list page headings.
- **Emphasis** (700, 15px): wordmark and overview counter values.
- **Headline** (600, 18px, 1.3): inbox reader subject.
- **Title** (600, 14px, 1.35): card titles, message subjects.
- **Body** (400, 14px, 1.45): default. Peer text is capped near 80ch, page heads near 75ch.
- **Meta** (400, 12.5px): card meta, owners, event lines, previews.
- **Label** (700, 12 to 12.5px, +0.05em, uppercase): column headers and section/panel titles only.
- **Mono** (12 to 13px): agent ids (`project/host/harness`), lease time left (600), keys, code.

### Named Rules
**The Mono Means Machine Rule.** Monospace is for identifiers an agent produced (ids, leases, tokens). Prose and human labels stay in the sans.

**The Tabular Rule.** Numerals are tabular (`font-variant-numeric: tabular-nums`) on the body so counts and lease times do not jitter on live updates.

## Layout

A single 1440px-max page with 16px padding (12px on phones). The board is a horizontal grid of five columns (open, claimed, blocked, review, done), each at least 220px wide, 8px gutters, scrolling horizontally with scroll-snap; at 520px and below each column is 86vw with mandatory snap. Task page is a content column plus a 260 to 340px actions column (32px gap), collapsing to one column at 820px. Inbox is a 2fr/3fr list-and-reader split with 24px gap, also collapsing at 820px, with the reader first when open. Overview agent rows are a five-column grid that reflows at 1100px and again at 520px.

**The State-Driven Actions Rule.** A page shows only the actions valid for its subject's current state, all in its PageHead card beside the title (they wrap under it at 820px and below): usually two to four buttons, the most likely next step as the primary button. Rarer actions still valid in that state go in a **More actions** menu (a DropdownMenu on the Overlay surface, labelled in words, never a bare "⋯"), with Cancel last below a divider in danger text. No action sits anywhere else on the page: content panels (plan, question, delivery, evidence) are read-only views, and the fact line's values (priority, size, project) are plain text, edited through **Details…** or the action's modal. An action that needs input opens a modal (a Dialog, or a Sheet for large content such as a plan or a merge stack) whose title is the action's verb; it traps focus, Esc closes it, it has a labelled **Close** button, and its submit button repeats the verb ("Merge 2 PRs"). A one-step action with no input runs at once and confirms with a toast, with **Undo** where the API can undo it. The thread's composer is the one inline input: posting is the commonest act and stays zero clicks away.

Task page actions by state:

| State | Primary | Also visible | More actions |
|---|---|---|---|
| Requested | Approve request | Decline request… | Details… |
| Open | Dispatch… | Wake… | Details…, Links and parent…, Move to backlog… |
| Planning (agent writing a plan) | — | Message this agent | Details…, Wake…, Force release…, Hand off session… |
| Plan waiting on you | Approve plan… | Request changes… | Details…, Message this agent, Force release… |
| Spec change waiting on you | Review spec change… | Message this agent | Details…, Force release…, Hand off session… |
| Claimed, working | Message this agent | Force release… | Details…, Wake…, Links and parent…, Hand off session… |
| Blocked on you (question) | Answer… | Force release… | Details…, Wake…, Message this agent |
| Blocked on another task | Open the blocking task | — | Details…, Links and parent…, Force release… |
| Blocked on something else | Message this agent | Force release… | Details…, Wake… |
| In PR, CI green | Merge… | Recheck, Pause auto-merge | Details…, Links and parent…, Message this agent, Force release… |
| In PR, CI failing | Open the failing check | Recheck | Details…, Wake…, Force release… |
| In PR, waiting | Recheck | — | Details…, Links and parent…, Message this agent, Force release… |
| Backlog | Start | Plan this | Details…, Links and parent… |
| Done | Ack | — | Details… |
| Cancelled | — | — | Details… |

Move to backlog is offered to held work only when it is a Plan this claim (the service refuses the rest); Dispatch only to an open task; Done has no Reopen (no service reopens a done task). Every row's More actions also holds Copy task id and, below the divider, Cancel task… (except Done and Cancelled). Modals: Merge (what merges, the stack or the PR as the merge status offers it, each PR's checks; the method is the repository's), Details (priority, size and project), Links and parent, Answer (the question, its choices, a reply), Approve plan and Request changes (the plan shown in full, an optional or required note), Review spec change, Force release, Wake, Dispatch, Move to backlog, Hand off session, Message this agent, Decline request, and Cancel (a ConfirmDialog naming the consequence).

Spacing rhythm is 4, 8, 12, 16, 24. Card stacks use 8px gaps; sections separate by 24px. Density is a requirement: a change may not fit fewer items per screen or add clicks to an intervention.

**The Small Screens Rule** (React pages; 360 to 430px phones are a supported size). A page is one column. Its PageHead actions collapse to the primary action plus **More actions** (`HeadActions`) under 640px of its container. Every Dialog and Sheet becomes a bottom sheet below 640px of viewport: full width from the bottom edge, at most 85% of the screen tall, scrolling inside, with its labelled **Close**. A touch pointer (`@media (pointer: coarse)`) gets 44px targets, whatever the density; a mouse keeps the dense sizes, so desktop density does not change. Nothing is hover-only: a Tooltip also opens on a tap and on focus, and exact figures are written on the page, not in a `title`. A `DataTable` under 640px of container reflows into one card per row (the first column as its title, the rest as label and value); charts stretch to their container. Container queries, not the viewport, decide the table and the head actions, so the gallery can show both at 390px beside the desktop ones.

## Elevation & Depth

Flat pages. Depth on the page is tonal: ground, then the band (a darker or lighter wash for a column), then the card sitting on it with a 1px border. Layers that float over other content (the board Key popover, picker and combobox lists, menus, tooltips, dialogs, toasts, the command palette) use the Overlay surface, a 1px Rule Strong border and the one `overlay` elevation (light: `0 6px 20px rgb(16 36 59 / 0.14), 0 1px 3px rgb(16 36 59 / 0.10)`; dark: `0 6px 20px rgb(0 0 0 / 0.40)` on the lighter Overlay tone). State changes show as border or background shifts (card hover darkens the border; a blocked card turns soft red), not lift.

### Named Rules
**The Flat Page Rule.** Nothing on the page casts a shadow: cards, columns, panels, lists, inputs and buttons separate by tone and 1px borders. The `overlay` elevation is the only `box-shadow`, and only a layer that floats over other content carries it. It never means state. (Replaces The Flat Always Rule.)

**The Selected Is An Outline Rule.** Keyboard selection and focus are a 2px ink (or focus-blue) outline with a 1px offset, never a fill.

## Shapes

Quiet geometry. Cards, panels, columns, lists and the reader use a 6px radius; buttons, the segmented control, form fields, chips, tips and the error bar 4px (React: `--radius: 6px`, `--radius-sm: 4px`). State glyphs are 10px circles, except blocked and urgent which become a 1px-radius square, so shape carries state without colour. Track rules and line swatches are straight bars (2px track, 4px swatch, 8px lease occupancy bar). Dividers are 1px rules; nothing is rounded beyond 6px except the circular glyphs, and there are only two corner sizes, 6px for containers and 4px for controls. The 1px `hairline` radius is used only on the blocked square glyph. The one literal `#000` in the stylesheet is the opaque stop of the phone project-filter fade mask (`mask-image`); it is an alpha mask, not a colour.

### Named Rules
**The Shape Carries State Rule.** Ring is open, half-filled is claimed, square is blocked, ringed centre is review, solid is done or live, a solid dot inside an outer ring is delivering (block cleared, train still moving), diagonal slash is cancelled, a dashed red ring is planning (block reserved, work not started) and a dashed amber ring with a centre is a plan awaiting the human. Do not reuse these shapes for non-state meaning.

## Motion

Two tokens, and nothing moves that is not one of them. **Fast** (`motion.fast`, 120ms, `cubic-bezier(0.2, 0, 0, 1)`): an overlay's enter and exit (fade plus a 4px slide toward its anchor, no zoom) and hover colour changes. **State** (`motion.state`, 1200ms, ease-out): the live-change highlight, a Selection-tone background on a card, row or count that a live update just changed, fading to its own fill, so a glance at the second screen shows what moved. No layout animation: cards never slide between columns, nothing bounces or pulses for attention. The primary button's 1px press nudge stays.

### Named Rules
**The Still When Asked Rule.** Under `prefers-reduced-motion: reduce` both tokens are `0ms`; the live-change highlight becomes a static 2px Selection-tone left rule that clears at the next render, so the change is still shown without motion. Motion is never the only sign of a change: the words on the card changed too.

## Iconography

State is drawn by Axle's own signal aspects (`.aspect`, React `StateLabel`), never by an icon. Beside that, [lucide](https://lucide.dev) icons (ISC, tree-shaken, inline SVG, `currentColor`, 14px, `aria-hidden="true"`) are allowed as a secondary cue inside a labelled control or link: chevrons on disclosures, selects and the More menu, external-link on `PR #123` and other links that open a new tab, copy, search, and the check on a selected picker option. shadcn primitives that ship an icon-only control are changed to carry words (the Dialog's X becomes a labelled **Close** button).

### Named Rules
**The Icon Beside A Word Rule.** An icon is never alone, never a state, and never replaces a verb. An ESLint rule fails any `lucide-react` icon whose parent has no text child.

## Components

### Buttons
- **Shape:** 4px radius, 30px tall, 12px horizontal padding, 13px/600 label.
- **Primary:** ink fill with ground-coloured text. Hover shifts to muted; active nudges 1px down (disabled under reduced motion).
- **Secondary:** card fill, ink text, Rule Strong border; hover to Surface 2 with ink border. Used for Force release, New task when open.
- **Danger:** soft red fill, danger text and border; hover fills solid danger. Used for Cancel task.
- **Link:** bare muted text for Log out and low-stakes actions.
- **Key button:** the board Key control is a `summary` styled as a secondary button; open, it takes the band fill and an ink border, and its popover (Overlay fill, Rule Strong border, the `overlay` elevation, 6px below the button) lists every glyph with a word.
- **Always labelled:** every button carries a verb label ("Post as you", "Create subtask", "Cancel task"). Never an icon-only button. Destructive forms confirm via JS.

### Cards (task card)
- **Corner / border:** 6px radius, 1px Card Border, Card fill, 10px 12px padding, 5px internal gap.
- **Content order:** title link (600, persistent 1px Rule Strong underline offset 3px that turns to ink on card or link hover), optional "Subtask of ..." line, state + project row, owner row ("Held by" or "Done by" + mono agent id + live/stale), lease meter, subtask progress.
- **Delivery chips:** a card shows its short id (`axl-` and eight hex digits, mono, muted) and, once a PR is linked, a mono `PR #123` link (`rel="noopener noreferrer"`). A delivering card's glyph always sits beside the stage word ("In PR"); a card parked in a stage it has not reached reads "waiting for Released". The GitHub source adds text chips beside it, each a labelled word, never colour alone: `CI passing` (ok outline), `CI failing` (danger soft fill), `CI pending` (warn soft fill) and `no CI` (quiet outline), each linking to the PR's checks; `merged 2h ago` (quiet outline, linking to the merge commit); and warn chips `PR closed unmerged`, `merged into <branch>`, `stack closed at #12` and `stalled · GitHub token rejected`. When another PR of the task's stack is stuck, the card keeps its current `PR #123` link and adds one more warn chip naming and linking to the stuck PR (`PR #30: stack closed at #20`). Release and deploy chips (later) follow the same pattern. A source failure also shows as a warn bar under the top bar ("Delivery paused: GitHub token rejected since 10:02 — …").
- **State:** a blocked card is soft red with a red border. Hover darkens the border and the title underline.
- **Selection:** j/k moves a 2px outline between `[data-nav]` cards.
- **Priority chips:** a task that is not normal priority carries one chip that names it in words: `urgent priority` (danger soft fill), `high priority` (warn soft fill) or `low priority` (quiet outline, Rule Strong border, muted text); normal priority shows nothing. It sits first in the detailed card's chip row and first among a compact row's chips, on Needs you cards about a task, and in the Key. It is never shortened to `urgent`, which is the urgent-mail chip; a card can carry both. The task page header says "priority: high" for every value, normal included. The board's Priority filter is a labelled segmented control (Any, Urgent, High, Normal, Low) on its own row under the board bar.
- **Standing job chip:** a task that came through a standing job carries a quiet chip that names it, `Standing job: Issue intake` (Rule Strong outline, muted text), after the plan-only chip in both densities; on the task page it links to the job's row on the project's Standing jobs page. It is identity, not state, so it never takes a signal hue.
- **Compact density:** one 30px row (signals wrap to a second line rather than being clipped in a narrow column) (4px 8px padding, 12px meta, 13px title): state glyph + status word, the title on one line with an ellipsis and the full title as its tooltip, the project only on an all-projects board, the holder in mono (or "open"), "lease 12m left", then text chips (warn or danger soft fill, 1px border, 3px radius, 11.5px/600) for priority (not normal), urgent, plan awaiting you, blocked on you, N blocked, N review and a low or expired lease, and the mono "done/total" count. The title shrinks first. A Done row's Ack sits beside it as a 24px secondary button.

### Needs you
An amber band (Warn Soft fill, Caution Amber 1px border, 6px radius) at the top of the board and the overview, rendered only when something waits on the human. Closed, it is one line: a `summary` that mirrors a column head (glyph, uppercase label, count in warn at 18px bold), then each kind counted in words in 13px/600 separated by muted middle dots ("1 plan · 2 CI failing"), and a secondary **Open ▸** / **Close ▴** button at the end. Open, the head gains its 2px amber rule and a card-filled list (1px row dividers) shows one row per card: the kind in uppercase warn text beside its glyph, the title on one line with an ellipsis, project, priority chip, agent, "waiting 12m", and one primary action at the row's end (Approve plan, Approve request, a Reply disclosure, Open the PR). A row's Reply opens beneath the row at full width; nothing else in the strip carries plan text or text boxes. Its open state is remembered per browser. Live refreshes keep it open and skip the band while a row's reply is open or focused. Under the list, a link opens the Needs you page.

The React **Needs you page** (`/ui/needs`) is built for the phone first: `TaskCard`s grouped under a kind heading with its count, one per row (two from 64rem of container), each with its state in words ("Waiting on you" amber for a decision, "Problem" red), the primary action that clears it and **More actions** (the other decisions, Open the page, Snooze for …, Dismiss). Reading or typing happens in an `ActionSheet`, a bottom sheet on a phone; what cannot be undone asks in a `ConfirmDialog`. Snoozed and Dismissed are `Disclosure`s below, each row with **Restore**.

The classic **Needs you page** (`?classic=1`, a top-bar tab with the count in amber) holds the full attention cards, one amber band per kind (its head: uppercase kind label and count), each band a responsive grid of cards (card fill, 2px amber border, red border and soft red fill for urgent mail), each led by the verb in uppercase warn text beside its glyph ("Approve plan", "Review", "Reply"), then the title link, project, agent and "waiting 12m", a clipped preview, and the action (Approve plan as primary, Request changes as an inline disclosure, or a labelled link). The top bar's "N need you" equals the card count and links to the page.

A **work request** card leads with "Work request · project ← agent · age", shows the title and first line of the body as framed peer text, and carries Approve request (primary), Decline and Reply as inline disclosures with labelled submit buttons. On the board, requests sit in a **Requested** lane (dashed amber ring beside the word) at the top of the open column; an approved task waiting for a session shows a "queued" badge (dashed ink ring beside the word).

A **No progress** card (key `no-progress`) is Axle's own text, not framed peer text: why autonomy stopped (the nudge count and since when), a reply box, Release task and Turn autonomy off. It replaces the task's Blocked on you card.

### Autonomy chips
Autonomy never speaks by colour alone. The board bar carries one chip, outlined and quiet when running ("Autonomy: pick up · Claude 5h 62% · week 81%") and Caution Amber outlined when held ("Autonomy held · Claude week 81%", "· no limit reading"); across projects it counts ("Autonomy on in 2 projects · 1 held"). A held project adds **autonomy held** to the top bar (the blocked glyph plus the words). A card being resumed carries an amber outlined "nudge 2 of 3" chip. On Projects, the Autonomy panel's summary carries the "held: …" chip; account lines at the limit read "— holding" and turn amber. While autonomy is off for the scope in view, a source banner under the top bar says so in words ("Autonomy off: …") with two labelled secondary buttons, **Enable for this project** and **Enable for all projects**.

### Plan panel
(In the React task page this panel is a read-only view, and Approve plan… and Request changes… open modals from the head card; see The State-Driven Actions Rule.) On the task page, above the lease: the latest plan as peer text in a card-filled box. While it awaits the human the panel takes the Needs-you treatment (warn soft fill, 2px amber border, warn title with the plan-awaiting glyph) and carries Approve plan plus a Request changes form with a required note.

### Columns
- **Band:** tinted wash, 6px radius, min-height 160px. Header is 40px with a 2px ink bottom rule, the column's aspect glyph, an uppercase label and a count at the right. The 2px head rules join into one continuous line across the board: each non-last head extends 8px into the gutter with a 2px by 10px vertical joint, so gutters read as junctions between blocks.
- **Done head:** the count reads "N unseen" (not a bare number). Under the rule sit a labelled **Ack all** button and a **History** link; when work has auto-acked, a muted line "N auto-acked, unseen" links to it and is hidden at zero. Each done card has a labelled **Ack** button beneath it, outside the card.
- **Waiting work shouts:** when the blocked or review column has cards, its glyph grows to 14px and its count to 18px bold in danger or warn. Empty columns stay quiet with a sentence of explanation.

### Shipping column
By default (`ui.board_delivery_layout = single`) work in delivery sits in one **Shipping** column between Review and Done, headed by the delivering glyph and capped like the status columns. It also holds claimed tasks with an open PR (board placement only). Each card carries a text tag saying what it waits on, first in its chip row (compact: right after the state): `Ready to merge` is the ok outline (the `CI passing` and `deployed` tone: ok border and text, no fill) when every open PR of its stack is clean; `needs your merge` is the warn chip (it waits on the human, like "plan awaiting you"), followed after a middle dot by what still stands in the way (`needs your merge · conflicts`, `· PR #12: CI failing`), so the words, not the colour, say whether it can merge; `PR open · agent working`, `merged · waiting for release`, `released · waiting for deploy`, `deployed` and `shipping` are quiet outlines (Rule Strong border, muted text). Needs-you cards (merge, urgent mail) sort first: Ready to merge, then a merge with a reason, then a plain merge; then by stage. Tags show only inside the Shipping column; the Key lists each one in words.

### Stage columns
With `ui.board_delivery_layout = stages`, projects with delivery stages add one column per enabled stage between Review and Done, in stage order (filtered to one project: its stages; all projects: the union, each task only in its own project's column). The head is the delivering glyph, the stage name, a middle dot and the count, set together on the left (`IN PR · 4`, uppercased by the label style). Empty stage columns say what they wait for: "Nothing waiting for merge", "Nothing waiting for release", "Nothing waiting for deploy". A project without stages shows today's five columns.

### Lease meter
A project-coloured 2px track with an 8px occupancy bar whose length is time left on the lease (red; amber when under a fifth remains; zero when expired), beside text "lease" plus mono time left. JS decrements it between server renders.

### Backlog row
One dense row per parked item, like the Queue's (`.queue-row`): number, title link, short id, then facts in words at 13px (priority when not normal, the plan, each blocker, the docs it names, creator and age) and labelled buttons (Plan this secondary, Start primary, the rank controls). An epic reads "Epic · 2 of 6 started" and expands (`details`) to an indented list of its subtasks. The backlog is not a signal state: no new hue, ink and muted text in both themes; its status mark is a dotted muted ring, always beside the word "backlog".

### Subtask stations
A row of 10px station glyphs joined by 2px ink segments, one per child, followed by "N of M subtasks done" (child rows show the status word plus owner only when one exists, with no "(open)" filler) and, when relevant, "N blocked" with the blocked glyph. "Show N subtasks" expands a vertical station list joined by a 2px rule.

### Tips
A tip explains an element whose words need more (a chip's reason, a count's scope, a mark's meaning); it is never the only place a state is named, and never a `title` alone, which keyboard and touch never show. Markup comes from `ui::tipped` (the chip macros use it for their `title` argument): a `.has-tip` wrapper around the element and its tip, a `span.tip` with a fresh id (`ui::components::tip_id`) and `aria-hidden="true"`, which the element names in `aria-describedby`, so a screen reader reads the tip as the description and the element's own words stay its name. A span with a tip takes `tabindex="0"`; a link or button is focusable already.
- **Shown:** on hover and on focus (`:focus-within`, so a tap on touch shows it too), under the element: ink text, Overlay fill, 1px Rule Strong border, 4px radius, the `overlay` elevation, 4px 8px padding, 12.5px/400, at most 320px wide and wrapping. Where CSS anchor positioning works it is fixed to the element and flips to stay on screen, so a scrolling board column never clips it; elsewhere `static/app.js` fixes it under the element (above it near the viewport's bottom), and without script it is absolutely positioned under the element.
- **Dismiss:** `Esc` hides the open tip until the pointer and focus have left it; moving the pointer onto the tip keeps it open (WCAG 1.4.13).
- **Use it for** meaning: blocked-by, nudge, overlaps, priority, ship and delivery chip reasons, the top bar's counts, a card's queued or requested mark and live or stale owner. **Keep `title`** where it only repeats visible words or gives an exact value (a truncated title, a station's status beside its word, exact token counts, `<time>`).

### Signal aspect + label
The universal state mark: a 10px glyph followed by its word (`.state`, `.presence`, `.importance`, `.token-state`). Text colour uses the text-safe twin for blocked, review, done and stale.

### Inputs / Fields
- **Style:** 30px tall, 1px Rule Strong border, 4px radius, Surface fill, 5px 9px padding. Labels sit above in muted 12px/600.
- **Hover / Focus:** border goes to ink on hover, to Focus blue with a 2px outline on focus.
- **Error:** soft red bar with danger text, 8px 10px padding.
- **Notice:** a one-line page notice at the top of the page (e.g. "Your session was refreshed, please try again."): Warn Soft fill, 1px warn border, 4px radius, warn 600 text, 8px 10px padding.

### Picker
A searchable choice (`picker::select` in `templates/components/picker.html`, enhanced by `static/picker.js`). The macro renders a labelled native `<select data-picker>` that works without JavaScript; the script hides it (still in the form, still submitted) and shows a text field with the Input style (30px, Rule Strong border, Surface fill) that filters a listbox popup on the Overlay surface (Rule Strong border, 4px radius, the `overlay` elevation, `z-index: 6`). Typing filters by a case- and accent-insensitive substring of the label or its group; optgroups become uppercase muted group heads. Keys: Down/Up, Home/End, PageUp/PageDown move; Enter chooses; Esc closes (and drops what was typed); Tab leaves. Every choice is written back to the select with a bubbling `input` and `change`, so forms and `hx-trigger="change"` behave as before; the text field's own `change` never leaves the picker, so leaving it after a search saves nothing. An option's hint (`PickerOptions::hint`, `data-hint`) is a Muted 12px line under its label in the list and its native tooltip, never in a chip.
- **When:** a picker for a long or growing list (agents, repositories, tasks, more than about 12 options) where typing beats scrolling. A short fixed list (importance, priority, range, group by) stays a native select. Every project choice is the `ProjectPicker`, which is this picker: no page has a native project select or side-by-side project buttons (`tests/ui/picker.rs` greps the templates for one).
- **Recent group:** options marked `data-initial` are what an empty field shows; typing matches every option and the server's results join them. The `ProjectPicker`'s Recent group is "All projects" (where offered), the five most active projects (the top bar's `project_activity` ranking, read from the shared counts) and the chosen project when it is not among them; the rest follow under **Projects**. A picker with more than `EMBED_MAX` (40) projects embeds only its Recent group and leaves the rest to `/ui/options/projects` (listed projects only), so without JavaScript such a select offers only the Recent group. A picker over a restricted set (the task page's subtask and add-project pickers, `ProjectPicker::restricted`) has no `src`: it embeds every allowed choice and filters only those, so a search never offers a project the form would refuse.
- **Org › Repo:** a project reads `org › name` (`Project::label`: the forge key's owner, or a local project's host, then the display name). The org is Muted, the name Text, in the picker's rows (`pick-org`) and in every project pill (`project-org`); the words stay whole for assistive tech and search. Typed text matches word by word, split on spaces, `›` and `/`, so `acme axle` finds `acme › axle`.
- **Single:** the field shows the chosen label and selects it on focus, so typing replaces it.
- **Multiple** (`multiple = true`): chosen values are chips (card fill, Card Border, 4px radius, 12.5px), each with its label and a labelled **Remove** button ("Remove claude@mbp" for assistive tech). Backspace in the empty field removes the last chip. The chips wrap up to two rows and then scroll; when they overflow, "N selected" shows beside them (it is always there for screen readers).
- **Server search** (`src`): for lists too long to ship, the typed text is appended to `src` (same origin) after 200 ms and the answer is a fragment of `<option>` elements (in `<optgroup>`s, which the picker keeps), merged with the selected options so a choice is never lost. "Searching…", "No matches" and "Search failed" are status text in a live region.
- **When `src`:** the list can grow without bound with the data (agents, tasks, repositories, message recipients), so shipping every option would make the page heavy or the list cut off. Point `src` at `/ui/options/{kind}?…&q=` (`agents`, `recipients`, `tasks`, `repos`, `projects`; `ui::options`), which ranks prefixes first, then recent activity, and caps at 20. The select then renders only the chosen values, plus the top few when the page already has them or one capped read finds them (Usage's agents, New message's recipients); a page whose request budget is tight (the task page, Engine) renders only the chosen values and leaves the rest to `src`. A list bounded by configuration (harnesses, hosts, projects in a form) filters itself without `src`.
- **Nothing chosen yet:** a required single picker starts with a blank option (no value, no text, selected), so the form cannot submit the first real option by accident; the script never shows it as a row and the field shows its placeholder.

**The Picker Says Selected Rule.** A selected option carries a check and the word "selected" beside its label, not only a tint, and its state is `aria-selected`. The keyboard's active option is a 2px Focus outline inside the row (The Selected Is An Outline Rule); hover is the Band wash.

### Settings list editor
A setting whose value is a list of short strings (today the auto-merge risk tiers' globs) is edited as lines, never as JSON. Its row (`setting-wide`) gives the controls the row's full width under the label and help. Each list is a `lines` field (`Field` with `control: "lines"` in `src/ui/settings.rs`): a labelled textarea (`.list-editor`) that says what one line holds ("High-risk paths, one glob per line"), mono 12.5px, `wrap="off"` and `white-space: pre` so an entry is never broken mid-word (a long one scrolls inside the field), sized to its lines (`rows` from the count, 3 to 24, plus `field-sizing: content`). A choice that goes with the lists (Default for unmatched paths) is a native select above them. Under each field a danger-text line (`[data-list-editor-check]`, `aria-live`) names every bad line in words ("Line 3: invalid glob "src/[": has an unclosed [."); `static/settings.js` fills it as you type, the server checks every rule again, and saving works without the script. The server trims lines and drops blanks and duplicates; a refused save names the list and line ("High-risk line 3: …") and never loses what was typed (in place: a warning toast and the field untouched; without script: the section re-rendered as typed with the reason on the row, 422). Typing in one list while the other's save is in flight is never lost: an answer replaces the row only when its fields still hold what that save sent, and focus stays where it was. Saving your presets brings the risk-tiers row back too (its picker offers them), but that answer never replaces a row edited since it was rendered. A choice of several named things that goes with the lists (the presets) is the multi-select Picker (`control: "picker-multi"`), each option's description as its hint. A **View JSON** disclosure shows read-only what the row would save and follows the edits (`hx-post` to `/ui/settings/preview`, the save's own parse and checks, writing nothing; `data-setting-preview`, so the stale-save guard ignores it); a value a save would refuse shows its reason there (`role="status"`). A new list-valued setting reuses all of this: give its `Kind` `lines` fields and a `*_from_lines` parser in `src/settings.rs` that names lines the same way. A list of `key = Name` lines (pull request label names) is the same field with its keys as the field's options (`data-list-keys`), checked as you type for unknown keys, missing names and repeats. A setting holding several named records (your presets) is one `fieldset.setting-group` per record, its legend naming it, plus an empty group that adds one; clearing a record's name removes it, with no buttons. The risk-tiers row adds **Test a path** (a text field never saved; its answer, `.setting-test-answer`, is in words) and **What this covers** (a disclosure under View JSON), both refreshed out of band by the same preview.

### Chat
`/ui/chat` (`templates/chat.html`, `static/chat.js`): a card-filled rail of agents (each row: project pill, `project · host · harness`, its state as glyph plus word, the held task, the last line, an `N unread` chip; the open one carries the 2px ink outline) beside the conversation. The log scrolls between a sticky header (2px ink rule under it, the agent named in full with its state word and a task chip, a muted italic "… is working" line during a turn) and a sticky input bar (44px textarea and Send, sized for a thumb). Bubbles are flat, 6px radius, 1px border: yours on the right in the Band tone with a Rule Strong border, the agent's on the left on the card with its peer frame in words; the sender's name heads every bubble, so position never carries authorship alone. Day separators use the uppercase label style. Quick replies are secondary buttons under the question. At 820px and below the rail becomes a full-screen sheet opened by the header's **All chats**. The React page (`ui/src/pages/chat/`) keeps the look and changes the phone flow: under 48rem of container the list is the first screen and a conversation takes the page with **Back to all chats** (a real URL, so the browser's Back works), and the composer is the shared `Composer` (`Ctrl`/`⌘` + `Enter` sends).

### Navigation
Navy top bar, 44px: the reversed logo (`ui::logo("reversed")`) beside the lowercase wordmark in Manrope, text tabs (active has a 2px Signal Orange bottom rule, the bar's own text colour and 600 weight, so it never reads by colour alone), a filter field, a live pulse of counts with glyphs, and Log out. The primary tabs are Home, Needs you, Board, Backlog and Activity. Needs you carries its count in bold amber (it waits on the owner); Backlog carries a **quiet count** (`.tab-count.is-quiet`: 400 weight, the bar's muted text), never the alert treatment, since a full backlog is not a problem; the tab's word says what it counts and its tip says why nothing starts. On phones the tabs wrap to their own row. The project scope is one searchable `ProjectPicker` that switches on choice (its **Set scope** button shows only without JavaScript). The Key button opens a popover explaining every glyph in words.

### Usage heatmap
The Usage page's "Last 12 months" grid: 53 Monday-first week columns by 7 weekday rows of 11px cells (2px radius, 3px gaps) on a card, month labels above and Mon/Wed/Fri beside, in muted 11px. A cell's fill is its level on the Heat ramp (no usage, then the quartiles of the year's non-zero days); days after today are dashed-rule outlines with no fill and no link. Colour never carries the amount alone: every cell's title and accessible name say the day, tokens and cost ("Tue 3 Dec 2026: 1.20M tokens, $4.10"), a text line above sums the year, and a "Less … More" legend sits below. On narrow screens the card scrolls sideways and opens on the newest week.

### Counters and lists
**Session handoff** on an agent row (and beside a task's owner): the state as a bold word
("Handoff: saved — clearing"), the reason as quiet 12px text ("context 72%"), **View handoff**
as a link and one secondary action (Hand off or Cancel handoff). The context chip is a mono
quiet outline ("Context 41%"); at or over the threshold it is the warn chip and says "high"
("Context 72% · high"), so the colour never carries it alone. The handoff page lists its steps
as an event log and shows the body as framed peer text.

Overview counters are one ruled line of label/value pairs inside a card; an alert counter turns danger. Agent rows, project rows, message lists and event logs are card-filled lists with 1px row dividers; unread messages are bold with a dot, urgent messages carry the soft red wash.

## Component library

**The rule:** a page composes components and never writes their markup itself. Each
component is the one place a named rule above is implemented, so a rule is enforced once.
`tests/ui/lint.rs` fails any page that hand-writes covered markup; there is no baseline and
no exception. It also fails a POST form without the CSRF field and any selector defined twice in
`static/app.css`. `/ui/components` (with `AXL_UI_GALLERY=1`) shows every component in every
state.

| Component | Where | Use for |
|---|---|---|
| `ui::csrf(token)` | `templates/components/ui.html` | The CSRF field, in every POST form |
| `ui::pill(p)` | ui.html | A project's name with its line swatch and key tooltip (Line Is Identity) |
| `ui::state(aspect, word)` | ui.html | A state glyph and its word, always together (Never Glyph Alone) |
| `ui::chip`, `ui::chip_link`, `ui::chip_quiet` | ui.html | Text chips; the word carries the meaning, the tone echoes it |
| `chips::delivery(card)` | `components/chips.html` | The task card's delivery chips (CI, merged, stalled, release, deploy), once for both densities |
| `ui::short_id`, `ui::empty`, `ui::loading`, `ui::error_line` | ui.html | Short ids; empty states that name the next action; loading and error lines |
| `ui::logo(variant, label)` | ui.html | The Axle symbol as inline SVG, paths copied exactly from `static/brand/axle-icon-color.svg`. Route fill is `--logo-ink` (HivePipe Navy on light, white on dark), accent `--brand-orange`; `"reversed"` forces the white route for a dark field such as the top bar. Empty `label` = `aria-hidden` (the wordmark beside it names it); otherwise `label` is its accessible name. Never redraw, stretch or recolour it |
| `ui::endorsement()` | ui.html | "A [Reyem Tech logo] product", signed-out pages only: the official logo unaltered, 144px wide (minimum 120), the light or dark file to suit the theme, alt "Reyem Tech", clear space equal to its R mark |
| `ui::flash(text, tone)`, `ui::toasts()` | ui.html | The one notice style (`warn` default, `ok`), and the toast region (`aria-live`) |
| `forms::action_form`, `forms::field_row`, `forms::check` | `components/forms.html` | A POST with one labelled button; a label above its control with a muted hint |
| `layout::page_head`, `section_head`, `card`, `list`, `settings_section` | `components/layout.html` | The one h1 and lede; section labels; a card; a card-filled row list; a settings group |
| `pulse::counts`, `pulse::tab_count` | `components/pulse.html` | The top bar's counts, each glyph beside its words |
| `project::adopt_notice` | `components/project.html` | A local project's "Git remote found" notice and its Move tasks and history POST |
| `Shell`, `TopBar` | `src/ui/components/shell.rs` | The one page layout and top bar: every page holds a `Shell` and extends `components/shell.html` |
| `picker::select(id, name, label, options, …)` | `components/picker.html` | A searchable single or multiple choice over a native select (`PickerOptions`, optional groups, optional server search); see Picker |
| `ProjectPicker` | `src/ui/components/project_picker.rs` | Every project choice: the searchable picker over a labelled native select, a Recent group before typing, `org › name` labels, "All projects" is `""`, the key is each option's tooltip |
| `DataTable` | `src/ui/components/table.rs` | A table with caption, numeric and mono columns and an empty line |
| `specs::table(list)` | `components/specs.html` | A plan's acceptance specs under the plan (task page, Needs-you card): framed as agent-written; a table where there is room, one labelled block per spec in a narrow container (container query on `.plan-specs`) |
| `ConfirmDialog` | `src/ui/components/dialog.rs` | A native `<dialog>` naming the act and its consequence before a destructive POST |
| `Composer` | `src/ui/components/composer.rs` | A reply or post box with quick replies and importance |
| Settings list editor | `templates/_setting_row.html` (`lines` fields), `static/settings.js` | A list-valued setting edited one entry per line, checked per line; see Settings list editor |

React components (`ui/src/components/`; primitives in `ui/`, the named rules once each in `patterns/`, shown in every state at `/ui/dev/gallery`):

| Component | Where | Use for |
|---|---|---|
| `PageHead`, `HeadActions` | `patterns/page-head.tsx`, `patterns/head-actions.tsx` | The one h1 and lede; the actions valid now, the primary plus **More actions** on a phone (State-Driven Actions, Small Screens) |
| `DataTable` | `patterns/data-table.tsx` | A table with caption and numeric columns and its loading and empty lines; one card per row under 640px. Optional: sortable columns (header buttons with `aria-sort`), a **Filter** field, and selection (a checkbox per row and **Select all shown**; on the cards a **Select** mode, also entered by a long press) |
| `SelectionBar` | `patterns/selection-bar.tsx` | A phone's actions on the ticked rows: stuck to the bottom, "N selected" and the PageHead's actions (primary plus **More actions**); hidden from 640px of container, where the PageHead holds them |
| `ConfirmDialog` | `patterns/confirm-dialog.tsx` | Asks before a consequential act, naming it and its consequence; opened by its trigger or by `open` (a head action), with an optional list (what a bulk action will do and skip) and a disabled confirm while there is nothing to do |
| `StatGrid` | `patterns/stat-grid.tsx` | Labelled figures (the counters), exact values written under them; two columns on a phone |
| `BarChart` | `patterns/bar-chart.tsx` | Bars against the largest value in SVG that stretches to its container, named with its sum; the figures are on the page beside it |
| `Composer`, `QuickReplies` | `patterns/composer.tsx` | The one inline input (Chat, later the Task page's thread): a growing multi-line box and its verb button; `Ctrl`/`⌘` + `Enter` sends, `Enter` adds a line, the draft kept per conversation in `localStorage`, **Sending…** and a locked box in flight, a failed send keeps the text and says why. Quick replies: a labelled group of small secondary buttons under the question |
| `Markdown` | `patterns/markdown.tsx` | Server-rendered markdown (the API's `html`, `service::markdown`: raw HTML escaped, safe links, images as links); the only place that sets HTML (ESLint) |
| `AgentList`, `ConversationHead`, `MessageLog` | `patterns/chat/` | Chat: the searchable agent list (state word, task, last line, **N unread**, the open one outlined), the sticky head with **Back to all chats** on a phone, and the bubbles (sender named on each, yours right on Band, the agent's left on the card with its frame, receipts and times in words) |
| `SelectField` | `patterns/select-field.tsx` | A labelled choice of a few fixed options (a page's filter) |
| `Shell`, `TopBar` | `patterns/shell/` | The one React page frame: the navy bar (logo, **Scope**, sections with counts, **More**, **Search or jump**, the counts as words beside glyphs, **Display**), one row plus a counts row and a **Menu** sheet below 1024px; the palette, the shortcut list and their keys; a **Not signed in** panel in place of a page that cannot read |
| `ScopePicker`, `Palette` | `patterns/shell/scope-picker.tsx`, `patterns/shell/palette.tsx` | The project scope (the ProjectPicker's `org › repo` groups after **All projects**) and Search or jump, both in a `CommandDialog` |
| `CommandDialog` | `ui/command.tsx` | A search field over a list in a dialog (inline Combobox): arrow keys, `Enter` picks, `Esc` closes; full screen under 640px with the field at the top for the on-screen keyboard |
| `Dialog`, `Sheet`, `Tooltip`, `Button` | `ui/dialog.tsx`, `ui/tooltip.tsx`, `ui/button.tsx` | Modals that are bottom sheets on a phone; tooltips on hover, focus and tap; 44px on a touch pointer |
| `TaskCard`, `PeerText`, `RowAction` | `patterns/task-card.tsx` | A card about one thing waiting (React Needs you): the state word beside its glyph, the kind, the title link, one line of facts, agent text framed as such (`PeerText`), then the one primary action that clears it and **More actions** for the rest, in headed groups. One per row on a phone, where the two buttons share the width; 44px on touch. `RowAction` is a list row's one secondary action in words (Restore) |
| `ActionSheet` | `patterns/action-sheet.tsx` | A decision that needs reading or input (Approve plan, Answer, Reply, Decline): what it is about, then a radio group of choices and a text box, each optional or required; the send button names the action and stays disabled, with the reason written under it, until the input is there. A bottom sheet on a phone |
| `ConfirmDialog` | `patterns/confirm-dialog.tsx` | An action that cannot be undone (Release, Merge, Reject install), naming what it does; opened by its trigger or controlled (`open`) from a menu item |
| `Disclosure` | `patterns/disclosure.tsx` | A labelled section that opens and closes (Needs you's Snoozed and Dismissed), the count in its label |

Hints (`.hint`) are muted 12px text, never a box. A warning that needs a box is a
`.callout` (Warn Soft fill) and carries its glyph and words.

## Do's and Don'ts

### Do:
- **Do** pair every signal glyph or state hue with a text label right beside it.
- **Do** keep red, green and amber for state, and use the text-safe twins (`danger`, `ok`, `warn`) for type.
- **Do** keep Signal Orange to the logo and the active tab; use `--brand-accent-text` for links.
- **Do** colour a project's track rule or swatch with its line colour, consistently across surfaces.
- **Do** surface tasks as bordered cards on column bands, 6px radius, no shadows; only floating layers take the `overlay` elevation.
- **Do** label every button with a verb; use ink for primary, bordered for secondary, soft red for destructive.
- **Do** use tabular numerals and mono for agent ids and lease times.
- **Do** make the blocked and review columns louder only when they hold work.
- **Do** define colours as tokens on `:root` with a dark `prefers-color-scheme` override; add new roles to both.

### Don't:
- **Don't** convey state by glyph or colour alone; a lone dot is a bug.
- **Don't** use `box-shadow` on page surfaces, gradient glows or a decorative accent hue.
- **Don't** use project line colours to mean status, or signal colours to mean project.
- **Don't** add icon-only buttons, icons that mean state, or external fonts, scripts, styles or images (strict CSP, one binary). Manrope is self-hosted and embedded; no other webfont.
- **Don't** nest cards inside cards; panels and lists are one level on the ground or band.
- **Don't** add chrome, extra clicks or padding that reduces how much state fits on screen.
- **Don't** dress it as a terminal or a generic SaaS dashboard.
