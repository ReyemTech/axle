# The one final check before committing: formatting plus the exact clippy line CI runs.
lint:
    cargo fmt --check
    cargo clippy --all-targets --features pg-tests -- -D warnings
