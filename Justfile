# homeCore — core CI recipes

# Run all CI checks
check: fmt clippy test

# Check formatting
fmt:
    cargo fmt --all -- --check

# Run clippy exactly as CI does (hc-scripts rust-ci.yml), so a green `just
# check` means a green CI lint step.
clippy:
    cargo clippy --workspace --all-targets --all-features -- \
        -D warnings \
        -A clippy::type_complexity

# Run tests as CI does: every test program side by side with cargo-nextest,
# then the doc tests, which nextest does not run.
test:
    cargo nextest run --workspace --all-features --no-tests=pass
    cargo test --workspace --all-features --doc

# Debug build
build:
    cargo build --workspace

# Release build
build-release:
    cargo build --workspace --release

# Remove build artifacts
clean:
    cargo clean
