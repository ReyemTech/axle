# The one final check before committing: formatting plus the clippy lines CI runs (the full
# build, then the thin `axl` and the library without its `server` feature).
lint:
    cargo fmt --check
    cargo clippy --all-targets --features pg-tests -- -D warnings
    cargo clippy -p axle-mcp --no-default-features --lib -- -D warnings
    cargo clippy -p axl --all-targets -- -D warnings
