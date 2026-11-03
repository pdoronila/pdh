default: check

check:
    cargo check --workspace --all-targets

test:
    cargo nextest run --workspace

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings

fmt:
    cargo fmt --all

# Kernel lines excluding tests (budget: 5,000)
loc:
    @cat crates/pdh-kernel/src/*.rs | wc -l

# Build all wasm plugins into ./plugins-dist (Phase 2)
plugins:
    @echo "no plugins yet (Phase 2)"

# Run the daemon with the dev profile (Phase 3)
dev:
    @echo "no daemon yet (Phase 3)"
