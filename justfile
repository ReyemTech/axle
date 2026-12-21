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
