# Visual identity review for the React web UI

Task `axl-eefc3a89`, under the React web UI epic `axl-e33fb271`.

**Decided 2027-01-02:** the owner approved **A1, B1, C1 and D1** and The State-Driven
Actions Rule as drawn.
- **A1:** the lowercase `axle` wordmark stays in Manrope.
- **B1:** body text stays in the system sans.
- **C1:** one `overlay` shadow, on floating layers only.
- **D1:** a written grant for the brand assets.

D1 and A1's outlined wordmark in the lockup SVGs are requested from the HivePipe/branding
project. `DESIGN.md` carries the approved rules.

The owner's brief: do not change the visual identity for its own sake, but check whether we
should, and follow HivePipe/Branding for the logo and typography.

**Short answer:** Axle already follows HivePipe/Branding. It has used the Navy, Mist and
Signal Orange palette, the Axle symbol derived from the HivePipe symbol, and Manrope headings
since `20deb24b0`. The React rebuild should **keep** the identity. This review proposes four
narrow **changes**, each driven by what shadcn/ui on Base UI brings that the server-rendered
UI never had:

- overlay elevation for floating layers;
- two motion tokens;
- a bounded icon set beside words;
- one fewer radius.

Mockups: `docs/superpowers/mockups/identity/index.html` (see "Viewing the mockups").

## Sources read

- `HivePipe/branding`: `BRAND-GUIDE.md` (release 1.1), `ASSET-LICENSE.md`,
  `previews/brand-preview.png` and `derivatives/axle/`, at `7a8c39e`. That is the same commit
  `static/brand/vendor.json` pins, so Axle's copies are current.
- `HivePipe/mobile`: `global.css` and `assets/BRAND-ASSET-LICENSE.md` (the same text as the
  branding repo's).
- `ReyemTech/apps/HivePipe` (HivePipe web): `src/app/globals.css`, `components.json` and
  `src/app/layout.tsx`.
- This repo: `DESIGN.md`, `PRODUCT.md`, `static/app.css`, `tests/ui/contrast.rs`,
  `templates/` and `.superpowers/2027-01-02-react-web-ui-revised-plan.md`.

One finding shapes the rest. **HivePipe web does not follow the current brand guide.** Its
theme is an older "Warm Industrial" palette: amber primary `oklch(0.75 0.18 75)`, teal accent,
warm off-white ground, 12px radius and a noise texture. Its type is DM Sans, IBM Plex Sans
and JetBrains Mono, loaded through `next/font/google`. HivePipe mobile does follow the guide:
Navy primary, Mist ground, Signal Orange as secondary and ring, and the system font. So
"what HivePipe does" below means the brand guide first, then mobile, and web only where it
adds something (shadcn conventions).

## Fixed: logo and typography (HivePipe/Branding)

### Logo

- **Symbol: adopted already, keep.** `ui::logo(variant)` inlines the paths of
  `static/brand/axle-icon-color.svg`, the guide's "Axle symbol derivative". The route is
  `--logo-ink` (Navy on light, white on dark) and the accent is `--brand-orange`. The guide
  allows the standalone symbol "at compact sizes", which is the 44px top bar.
- **Lockup: the guide defines one, but we should not ship it as is.**
  `derivatives/axle/axle-horizontal-*.svg` and `axle-stacked-*.svg` set the word "Axle" as
  live SVG `<text font-family="sans-serif" font-weight="700">`. It is not outlined, so it
  renders in whatever sans the viewer's machine has: Helvetica, Arial, DejaVu. That breaks
  the guide's own rule against retyping a wordmark. It also contradicts `PRODUCT.md`, which
  says the wordmark is lowercase `axle`.

  Today the top bar sets `axle` in Manrope 700 beside the symbol. That is consistent and
  self-hosted. The guide calls for Manrope for display, so the wordmark is in a brand face.
  See **Decision A**.
- **Endorsement: keep.** "A [Reyem Tech logo] product" appears on signed-out pages only,
  using the official logo file unaltered, 144px wide (the minimum is 120), with clear space
  equal to its R mark. This is as the guide says.
- **React:** `ui/src/components/patterns/Logo.tsx` inlines the same paths, because an inline
  SVG needs no extra request and `currentColor`-style tokens keep it themeable. The source
  files stay under `static/brand/` (vendored by `scripts/vendor-brand.sh`, hashes in
  `static/brand/vendor.json`). A vitest test compares the component's path data to
  `axle-icon-color.svg`, as `ui::logo` is kept in step today.

### Typography

| Role | Face | Weights used | Source | Status |
|---|---|---|---|---|
| Display: page title, headline, emphasis, wordmark, counter and tile values, dialog titles | **Manrope** (variable, Latin subset) | **600** (titles, headlines), **700** (wordmark, emphasis, counter values) | `@fontsource-variable/manrope` 5.3.0, `static/fonts/manrope-latin.woff2`, 24.3 KB | In use; keep |
| Body, labels, meta | System sans: `system-ui, -apple-system, "Segoe UI", Roboto, sans-serif` | 400, 600, 700 | The OS | In use; keep (Decision B) |
| Mono: agent ids, leases, keys, code | `ui-monospace, SFMono-Regular, Menlo, Consolas, monospace` | 400, 600 | The OS | Keep |

The guide says: "use Manrope or a similar geometric sans for display headings and Inter or
a system sans for body text". Both body options comply. The current system stack costs
nothing, renders natively at 12.5 to 14px on every OS, and has tabular numerals in
SF, Segoe and Roboto. Inter (`@fontsource-variable/inter` 6.0.3, `inter-latin-wght-normal.woff2`,
**49.3 KB**, OFL 1.1) would make the body look the same on every OS and match the guide's
first choice. It would also triple the font weight on a page whose budget `PRODUCT.md` keeps
small. See **Decision B** (decided: B1, system sans).

**How fonts are vendored (both options):**

- `scripts/vendor-static.sh` fetches the pinned npm tarball and copies the `.woff2` and its
  `OFL.txt` into `static/fonts/`. It records each file's SHA-256 in `static/vendor.json`;
  `--check` verifies them.
- `src/ui/assets.rs` embeds the files in the binary and serves them under a
  content-hashed URL. It also rewrites the `url("fonts/…")` in `app.css` to the hashed
  name.
- `@font-face` uses `font-display: swap` and the Latin `unicode-range`. No request goes to
  another origin, and `PAGE_CSP` stays as it is: its `default-src 'self'` covers fonts.
- **React:** Vite copies nothing from a CDN. `ui/src/styles/fonts.css` declares the same
  `@font-face` with the same file from `static/fonts/` (imported by path, so Vite
  fingerprints it into `ui/dist/assets/`), and the binary embeds `ui/dist` as it embeds
  `static/`. `tests/ui/contrast.rs::manrope_is_for_headings_only` gains `tokens.css` as a
  second input.
- No Gilroy file is ever shipped. The HivePipe wordmark is outlined artwork, and
  `tools/gilroy-bold-hivepipe-outlines.txt` in the branding repo holds outlines only.

### Licence check

| Asset | Licence | May Axle bundle it? |
|---|---|---|
| Manrope (font) | SIL OFL 1.1, no Reserved Font Name declared (`static/fonts/OFL.txt`) | **Yes.** It may be bundled, embedded, subset and redistributed with the software, provided `OFL.txt` ships with it (it does) and the font is not sold on its own. Subsetting is allowed because there is no Reserved Font Name. |
| Inter (font, if Decision B picks it) | SIL OFL 1.1, no Reserved Font Name (package `LICENSE`) | **Yes**, on the same terms. Vendor its `LICENSE` as `static/fonts/Inter-OFL.txt`. |
| Gilroy (HivePipe wordmark face) | Commercial | **No.** It is not needed: Axle never sets HivePipe's wordmark. |
| Axle symbol, favicons, app icons, Reyem Tech logo | `ASSET-LICENSE.md`: "provided for HivePipe brand use. All rights are reserved unless HivePipe grants written permission for another use." | **Only with written permission.** `static/brand/NOTICE.md` already states they are "used in Axle with permission", excludes them from Axle's licence, and requires a fork to remove them. What is missing is the written grant itself: neither the branding repo nor this repo records one. See **Decision D**. |
| lucide icons (if the icon change is accepted) | ISC | **Yes.** Keep the licence line in `ui/THIRD-PARTY.md`, or vendor `lucide.LICENSE` as `static/` does for uPlot. |

A note on "open source": Axle's `LICENSE` is **Elastic License 2.0**, which is source
available, not an OSI open-source licence. This does not change the font answer: the OFL
allows bundling with any software, including commercial software. It does make the
trademark separation in `NOTICE.md` the right model, and it should stay.

## Open: each area

Legend: **Keep** means the current rule and values carry into `tokens.css` unchanged.
**Change** means the proposed `DESIGN.md` diff on this branch edits it.

### Summary

| Area | Axle now | HivePipe | Recommendation |
|---|---|---|---|
| Colour palette | Navy, Mist, Signal Orange for brand only, blue focus | Guide: the same four colours. Mobile: orange ring and secondary fill. Web: old amber and teal | **Keep** |
| Signal aspects and state colours | Three signal hues, each with a text-safe twin; shape carries state | None beyond destructive and success | **Keep** |
| Density and spacing | 4/8/12/16/24; 30px controls; 14px body | Mobile: 44px touch targets; web: shadcn defaults (36px, `p-6`) | **Keep**, and pin shadcn's sizes to ours |
| Radius | 6 / 4 / 3 / 1px | Web 12px; mobile 16px (`rounded-2xl`) | **Change (minor):** 6 and 4 only |
| Shadows and elevation | Flat, no shadows anywhere | Web: shadcn shadows on inputs and popovers, a noise texture | **Change (narrow):** one overlay shadow, floating layers only (Decision C) |
| Motion | None (a 1px press nudge) | Web: `tw-animate-css` enter and exit | **Change:** two tokens, overlays and live-change highlight, off under reduced motion |
| Iconography | CSS signal aspects; text arrows; no icon set | Web: lucide through shadcn | **Change:** lucide allowed beside a word, never for state or alone |
| Dark themes | Light, system dark, owner dark; deep navy ground | Mobile dark: lighter navy (#10243B ground). Web: near-black | **Keep** |

### Colour palette: keep

- **Now:** Mist ground `#f3f5f8`, Navy ink `#10243b`, white cards, a navy top bar in both
  themes. Signal Orange `#f66a3d` appears only in the logo and the active tab underline. Its
  text twin `#b5441b` / `#ff8a5c` is used for links. Focus is blue (`#1f5fd1` / `#7aa7ff`).
  There are six project line hues and six chart hues, all contrast-tested.
- **HivePipe:** the guide's palette is exactly Navy, Signal Orange, White and Mist, with
  "Avoid low contrast orange text". Mobile uses Navy as `--primary`, orange as `--secondary`,
  and orange as `--ring`. Web uses an amber and teal palette that predates the guide.
- **Why keep:** Axle's palette is the guide's palette. Mobile's orange ring is the one
  divergence, and it fails. Signal Orange on Mist is **2.73:1**, and on white it is **2.98:1**,
  under the 3:1 that WCAG 1.4.11 sets for a focus indicator. Axle's blue ring passes
  (`the_focus_ring_is_blue_not_orange`). An orange button fill would also compete with
  Occupied Red for "act now". The Orange Is Brand Rule prevents that, and it should stay.
- **React mapping (new, no new values).** shadcn's role names map onto existing tokens in
  `tokens.css`, so primitives restyle without new colours:

  | shadcn role | Axle token |
  |---|---|
  | `background` / `foreground` | `ground` / `ink` |
  | `card` / `card-foreground` | `card` / `ink` |
  | `popover` / `popover-foreground` | `overlay` / `ink` |
  | `primary` / `primary-foreground` | `ink` / `ground` |
  | `secondary` / `secondary-foreground` | `card` / `ink` |
  | `muted` / `muted-foreground` | `band` / `muted` |
  | `accent` / `accent-foreground` | `surface-2` / `ink` |
  | `destructive` | `danger` |
  | `border` / `input` | `card-border` / `rule-strong` |
  | `ring` | `focus` |

  shadcn's `accent` is a hover wash, not Axle's accent text. The link colour stays
  `accent-text`.

### Signal aspects and state colours: keep

- **Now:** Occupied Red, Clear Green and Caution Amber are glyph hues, each with a text-safe
  twin (`danger`, `ok`, `warn`). The ring, half, square, centred-ring and filled aspects carry
  state by shape, and every glyph sits beside its word.
- **HivePipe:** the guide has no state system. Mobile has `destructive` only, and web has
  `destructive` plus a `success` token.
- **Why keep:** this is Axle's product grammar, not brand decoration, and nothing in HivePipe
  replaces it. Red is a crimson (`#d7263d`), well apart from Signal Orange. The React
  `StateLabel` pattern takes a required `word` prop, so The Never Glyph Or Colour Alone Rule
  becomes a type error rather than a lint.

### Density and spacing: keep, and pin shadcn to it

- **Now:** a 4 / 8 / 12 / 16 / 24 rhythm, 30px controls, 14px body, 12.5px meta, cards padded
  10px by 12px. Compact rows are 30px.
- **HivePipe:** mobile uses 44px touch targets and `rounded-2xl` cards, which is right for a
  phone. shadcn's "new-york" defaults are 36px buttons (`h-9`), `p-6` cards and a 14px body.
- **Why keep:** `PRODUCT.md` says "a redesign may not fit less on screen or add clicks".
  shadcn's defaults would cost about 20% more height per card and per control row. The
  change is to write the overrides down: Button `h-[30px] px-3 text-[13px]`, Input
  `h-[30px] px-[9px]`, Card `px-3 py-2.5 gap-[5px]`, Table rows `h-8`. The gallery route
  checks each. Tailwind 4's 4px spacing scale matches the rhythm as it is. Touch targets on
  phones are left to the per-screen briefs. Today's UI has no coarse-pointer sizing
  either.

### Radius: change (minor), 6px and 4px only

- **Now:** 6px for cards, panels and columns; 4px for buttons and the segmented control; 3px
  for fields, chips, tips and the error bar; 1px for the blocked square glyph.
- **HivePipe:** web uses `--radius: 0.75rem` (12px). Mobile uses 16px on cards.
- **Recommendation:** keep the small radii. At 30px row height a 12px corner eats the chip
  and title gutters, and large soft corners read as the "generic SaaS dashboard" that
  `PRODUCT.md` rules out. But **fold 3px into 4px**. The 1px difference is invisible at
  12.5px type, and two steps map cleanly onto shadcn: `--radius: 6px` with
  `--radius-sm: 4px` overridden in `@theme`. The blocked glyph keeps its 1px `hairline`; it
  is a shape, not a corner. `static/app.css` is unchanged until the React pages replace it.

### Shadows and elevation: change (narrow)

- **Now:** The Flat Always Rule forbids any `box-shadow`. Depth is tonal: ground, then band,
  then card, with 1px borders. The board's Key popover and the picker list float with only a
  border. This works because there are two such layers, both small.
- **HivePipe:** shadcn "new-york" puts `shadow-xs` on inputs and buttons and `shadow-md` or
  `shadow-lg` on popovers, menus and dialogs. Web adds a 3% noise texture.
- **Recommendation:** keep every page surface flat: cards, columns, panels, lists and
  inputs. Add **one** elevation, `overlay`, used only by layers that float over other
  content: popover, menu, combobox list, tooltip, dialog and toast.
  - **Light:** the overlay surface is white, with a Rule Strong 1px border and
    `0 6px 20px rgb(16 36 59 / 0.14), 0 1px 3px rgb(16 36 59 / 0.10)`.
  - **Dark:** shadows barely read on navy, so the overlay is one tonal step up (`#1b3350`,
    the Navy field of the top bar) with a Rule Strong border and
    `0 6px 20px rgb(0 0 0 / 0.40)`.
  - Measured on `#1b3350`: ink **11.75:1**, muted **5.30**, danger **4.66**, warn **6.04**,
    ok **5.84**, accent text **5.53**, focus **5.38**, Rule Strong **3.20**. Each passes
    its AA threshold.
  - **Why:** the React UI gains many floating layers: Base UI Combobox, Menu, Dialog, Toast
    and Tooltip, plus the command palette. On a dense board a border-only popover merges into
    the cards under it, because both are white with a grey border. One shadow on the layer
    that is actually above is the cheapest clear cue, and it carries no meaning, so no rule
    about state is at stake. The rule is renamed **The Flat Page Rule**.
  - If the owner prefers flat everywhere, the alternative is an `overlay` surface one tone
    off the card plus a 2px Rule Strong border. See **Decision C**.

### Motion: change, two tokens

- **Now:** there is no motion. There is a 1px press nudge on primary buttons, removed under
  `prefers-reduced-motion`. Live updates swap in place with no cue.
- **HivePipe:** web uses `tw-animate-css`: shadcn's fade and zoom on enter and exit for
  dialogs and popovers, about 150 to 200ms.
- **Recommendation:**
  - `motion.fast` (**120ms**, `cubic-bezier(0.2, 0, 0, 1)`): overlay enter and exit (fade
    plus 4px slide, no zoom) and hover colour changes.
  - `motion.state` (**1200ms**, ease-out): a live-change highlight. A card, row or count
    that an SSE update just changed gets a Selection-tone background that fades to its own.
    The owner glances at a second screen, and the highlight answers "what just changed?",
    which `PRODUCT.md`'s first principle asks for.
  - No layout animation: cards never slide between columns and nothing bounces. Under
    `prefers-reduced-motion: reduce`, both tokens are `0ms`. The highlight then becomes a
    static 2px Selection-tone left rule that clears at the next render. The change is still
    shown, without motion.
  - The highlight is never the only sign of a change. The card's words already changed.

### Iconography: change, bounded

- **Now:** there is no icon set. State is drawn by CSS signal aspects (`.aspect`) and
  stations. Direction uses text arrows (`→`, `▸`, `▴`). Every button is a verb label, and
  icon-only buttons are forbidden.
- **HivePipe:** web uses lucide, as shadcn's `iconLibrary`. shadcn primitives import lucide
  for the Select chevron, the Dialog close X, the Checkbox check and the Combobox chevron.
- **Recommendation:**
  - Keep the signal aspects as Axle's own component (`StateLabel`, CSS or inline SVG). They
    are the identity, and shape carries state.
  - Allow lucide (ISC, tree-shaken, inline SVG, `currentColor`, `aria-hidden`) at 14px only
    as a secondary cue **beside a word**: chevrons on disclosures and selects, external-link
    on `PR #123`, copy, search and check on a selected picker option.
  - Never use lucide for state, never alone, and never in place of a verb.
  - The shadcn Dialog's icon-only X becomes a labelled **Close** secondary button.
  - An ESLint rule fails any `lucide-react` import whose parent has no text child.
  - **Why:** the primitives pull lucide in anyway, so banning it means forking every
    primitive. Bounding it keeps The Never Glyph Or Colour Alone Rule intact. Text arrows
    render differently on every OS and font, while lucide chevrons are consistent.

### Dark themes: keep

- **Now:** there are three themes from one token set: light, system dark
  (`prefers-color-scheme` unless the owner chose light) and owner dark (`data-theme="dark"`).
  The two dark blocks are identical, and `the_two_dark_blocks_agree` tests that. The ground
  is deep navy `#0a1726`, the band `#0e1f33`, cards `#162c45` and the top bar `#071320`.
- **HivePipe:** mobile dark uses ground `#10243B` (Navy itself), cards `#203D5C` and a
  peach primary `#FFD5C6`. Web dark is a neutral near-black.
- **Why keep:** Axle's ground sits one step under Navy. That leaves three tonal steps (band,
  card, overlay) before the text gets close. Mobile's card `#203d5c` would drop dark muted
  text to **4.60:1** and Rule Strong to **2.78:1**, under 3:1. Axle's navy grounds are also
  the brand colour, where web's near-black is not. In React, `tokens.css` is written once
  per role, with the dark values emitted into both selectors from one list, so the two dark
  blocks cannot drift.

## Constraints every change above keeps

- **Contrast:** 4.5:1 for text, muted, accent text and the text-safe twins on the ground,
  card, band, surface and overlay; 3:1 for Rule Strong, the focus ring and each chart series.
  This holds in light, system dark and owner dark. `tests/ui/contrast.rs` enforces it for
  `static/app.css` today and gains `ui/src/styles/tokens.css` in the React build. The new
  `overlay` tokens are measured above. `cargo test --test ui contrast::` passes on this
  branch, where `app.css` is unchanged.
- **No glyph or colour alone:** lucide icons and the live-change highlight are both
  secondary to words. Signal aspects keep their required word.
- **Density is a feature:** there are no larger controls, no larger radius and no extra
  padding, and shadcn defaults are overridden to Axle's sizes.
- **No external assets:** fonts and icons are self-hosted and embedded, and the CSP is
  unchanged.
- **Three themes:** every new token has a light value and one dark value, emitted into both
  dark selectors.

## Layout direction shown in the mockups

The mockups also show three layout improvements. They are arguments for the React redesign
briefs, not identity rules, and each keeps or raises density:

- **Needs you:** a dense row per item, grouped by kind. Each row has its primary action at
  the end and a disclosure for the plan or reply, instead of a grid of tall cards. This fits
  about twice as many items per screen with no extra click, because the action stays on the
  row.
- **Task:** after two rounds of owner feedback, the task page's actions are **state-driven**.
  The head card shows only the actions valid in the current state, usually two to four,
  with the most likely next step as primary. Rarer ones go under **More actions**, with
  Cancel last. Nothing else on the page is an action. The plan, question and delivery
  panels are read-only, and the fact line's values are plain text. Every action that needs
  input opens a modal whose title is its verb. The composer stays inline. The mockups show
  three states:
  - plan waiting on you: **Approve plan…** and Request changes…, with the Approve plan modal
    open;
  - in PR with CI green: **Merge…**, Recheck and Pause auto-merge, with the Merge modal open
    on a 2-PR stack;
  - blocked on you with a question: **Answer…** and Force release….

  `DESIGN.md`'s The State-Driven Actions Rule has the full table of states and actions.
- **Board:** unchanged columns and cards, plus the live-change highlight on one card and the
  overlay elevation on the open Key popover. These are the two places the identity changes
  show.

## Viewing the mockups

`docs/superpowers/mockups/identity/` is plain HTML and CSS, with no script and local fonts.

- `index.html` links a compare page per screen and theme. Each compare page stacks the
  **current** identity above the **proposed** one.
- The current frames use a verbatim copy of `static/app.css`. The proposed frames add
  `proposed.css` on top.
- The data is fake.
- Serve locally: `python3 -m http.server 4180 --bind 127.0.0.1 --directory
  docs/superpowers/mockups/identity`.
- `_build.py` regenerates the frames.

## Owner decisions

**A. The wordmark beside the symbol.**
- **A1 (recommended):** keep lowercase `axle` in Manrope 700 as live text in the app. Ask
  HivePipe/Branding to outline the derivative lockups' wordmark in Manrope, so the
  horizontal and stacked files are fixed artwork that matches the app.
- **A2:** ship `axle-horizontal-*.svg` as is, with capital "Axle" in the viewer's default
  sans.
- **A3:** capital "Axle" in Manrope in the app, and update `PRODUCT.md`.

**B. Body font.**
- **B1 (recommended):** keep the system sans. It costs 0 KB, it is native, and the guide
  allows it.
- **B2:** vendor Inter variable, Latin subset (49.3 KB, OFL 1.1). Every OS then looks the
  same, as the guide's first choice.

**C. Elevation for floating layers.**
- **C1 (recommended):** one `overlay` shadow, used only on popovers, menus, combobox lists,
  tooltips, dialogs and toasts. Pages stay flat.
- **C2:** flat everywhere. Overlays use a tonal `overlay` surface plus a 2px Rule Strong
  border instead.

**D. Brand asset permission.**
- **D1 (recommended):** add one line to HivePipe/Branding's `ASSET-LICENSE.md`, granting
  Axle written permission to use and redistribute the Axle derivative, favicons and Reyem
  Tech logo in Axle's distributions. `NOTICE.md` then cites it.
- **D2:** leave it as is, relying on `NOTICE.md`'s "used with permission" with no written
  grant on record.
