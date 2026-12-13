# Brand assets

The files in this directory are HivePipe marks: the Axle horizontal lockups (color and
reversed, as SVG and 1024 px PNG) and the Axle icon, which adapt the HivePipe symbol. The
README, the docs and the Helm chart's Artifact Hub icon use them, with permission.

**They are not covered by this repository's Elastic-2.0 licence.** The licence in `LICENSE`
applies to Axle's code and documentation only. You may not use these marks for another
product, and a fork must remove or replace them unless HivePipe grants written permission.

- Source: [HivePipe/branding](https://github.com/HivePipe/branding), commit
  `7a8c39e7e899fd999ca56e68ddcc1f9672422ea4` (release 1.1), `derivatives/axle/`.
- Copied byte for byte by `scripts/vendor-brand.sh`, which pins each file's SHA-256 in
  `vendor.json`; `scripts/vendor-brand.sh --check` verifies them. Never edit, redraw, recolour
  or re-export a file here; change it in the branding repo and vendor it again.
- The one exception is `axle-icon-opaque-512.png`, the Helm chart icon: the same script
  flattens `axle-icon-color-512.png` onto a white square, unchanged otherwise, because
  Artifact Hub's dark theme hides the navy route on a transparent background.
- `axle-logo.svg` is a byte-for-byte copy of the branding repo's
  `derivatives/axle/axle-icon-color.svg`, kept at the path older published chart versions use
  as their Artifact Hub icon so they show the current mark. Do not reference it from new
  files.
- How to use them: the branding repo's `BRAND-GUIDE.md` (clear space, minimum sizes, the
  "A [Reyem Tech logo] product" endorsement, misuse). The Reyem Tech logo itself is in
  [`static/brand/`](../../static/brand/NOTICE.md).

The branding repo's `ASSET-LICENSE.md`, verbatim:

> # Asset use
>
> These HivePipe identity assets are provided for HivePipe brand use. All rights are reserved
> unless HivePipe grants written permission for another use. This note does not grant
> trademark rights.
