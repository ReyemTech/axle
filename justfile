# The one final check before committing: formatting plus the clippy lines CI runs (the full
# build, then the thin `axl` and the library without its `server` feature).
lint:
    cargo fmt --check
    cargo clippy --all-targets --features pg-tests -- -D warnings
    cargo clippy -p axle-mcp --no-default-features --lib -- -D warnings
    cargo clippy -p axl --all-targets -- -D warnings

# Install Cargo cache routing and the hourly user sweeper on macOS (launchd) or Linux
# (systemd). The installer previews the sweep before enabling the timer.
install-cargo-sweeper:
    scripts/install-cargo-sweeper.sh

# Preview cleanup candidates without deleting any build output.
sweep-cargo-cache:
    scripts/sweep-cargo-cache.sh --dry-run

# The React UI's one check (ui/): format, lint, types, tests with coverage, duplication, the
# file line limit and the build. Run once if you touched ui/.
ui-check:
    cd ui && npm ci && npm run check

# The Vite dev server on 127.0.0.1:5173, /ui/api proxied to AXL_PREVIEW_TARGET (production by
# default). It injects <style> for hot reload, so it cannot hold the page CSP: builders only.
ui-dev:
    cd ui && npm ci && npx vite --host 127.0.0.1 --port 5173

# The built bundle on 127.0.0.1:4173 under the production page CSP, reading production through
# the proxy (read-only unless AXL_PREVIEW_WRITES=1), with the component gallery built in. See
# docs/web-ui.md, "React UI preview".
ui-preview:
    cd ui && npm ci && VITE_GALLERY=1 npm run build && npx vite preview --host 127.0.0.1 --port 4173 --strictPort

# The Playwright specs (ui/e2e/: @csp, @axe, @popups at desktop size and 390x844) against a
# real `axl serve` embedding the bundle built with the gallery. Needs `npx playwright install
# chromium` once.
ui-e2e:
    cd ui && npm ci && VITE_GALLERY=1 npm run build
    AXL_REQUIRE_UI=1 cargo build --bin axl
    cd ui && npx playwright test
