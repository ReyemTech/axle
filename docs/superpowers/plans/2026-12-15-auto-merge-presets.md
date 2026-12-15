# Auto-merge risk-tier presets: plan

Design: `docs/superpowers/specs/2026-12-15-auto-merge-presets-design.md`. Each step is one
PR, stacked.

1. **Engine side** (this PR).
   - The eight preset files and `delivery::engine::tier_presets` (catalogue, `find`,
     `resolve`).
   - The optional `presets` field in `delivery.auto_merge_tiers`, checked for name syntax
     only (at most 20).
   - `delivery.auto_merge_presets` (owner-level).
   - `Effective::auto_merge_tiers()` merges the presets; an unknown name makes every path
     high with the reason (`RiskTiers::all_high_because`).
   - Settings rows: a **Presets** text field on the tiers row (so the list editor never
     drops presets) and a JSON field for custom presets, until steps 2 and 3 replace them.
   - Tests: golden tables per preset, merge rules, unknown name, validation, a UI save.
2. **UI**: the Auto-merge section with a preset picker (Built-in / Yours), the merged
   result, the preview (htmx, 500 ms debounce, plus a no-script Preview button),
   `recent_pr_snapshots` (store_matrix! test), the "uses your default tiers" notice, both
   themes.
3. **Custom presets page**: fork, edit, delete (refused while in use, naming projects),
   import and export as JSON or TOML, Save as preset.
4. **Agent suggestions**: the catalogue with detect rules in `settings_get`; Apply and Edit
   quick replies with server-side checks; tests that a forged option writes nothing and
   agent tokens cannot write.
5. **Later**: the remaining 16 built-in presets, data only, a golden table each.
