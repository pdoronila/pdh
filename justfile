default: check

check:
    cargo check --workspace --all-targets

test:
    cargo nextest run --workspace
    cd plugins && cargo test -q --target "$(rustc -vV | sed -n 's/host: //p')" -p tool-edit -p tool-search -p tool-diagnostics -p tool-git -p web-fetch -p web-search -p model-bedrock -p commands-core

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cd plugins && cargo fmt --all --check && cargo clippy -q -- -D warnings

fmt:
    cargo fmt --all
    cd plugins && cargo fmt --all

# Kernel lines excluding tests (budget: 5,000)
loc:
    @cat crates/pdh-kernel/src/*.rs | wc -l

# Build all wasm plugins into ./plugins-dist/<name>/ (artifact, manifest, schema)
plugins:
    #!/usr/bin/env bash
    set -euo pipefail
    (cd plugins && cargo build --release -q)
    rm -rf plugins-dist && mkdir -p plugins-dist
    for manifest in plugins/*/pdh-plugin.toml; do
      dir=$(dirname "$manifest"); name=$(basename "$dir")
      artifact=$(sed -n 's/^artifact = "\(.*\)"/\1/p' "$manifest")
      mkdir -p "plugins-dist/$name"
      cp "$manifest" "plugins/target/wasm32-wasip2/release/$artifact" "plugins-dist/$name/"
      if [ -f "$dir/config.schema.json" ]; then cp "$dir/config.schema.json" "plugins-dist/$name/"; fi
      echo "plugins-dist/$name"
    done
    # Process plugins: native binaries next to their manifest.
    cargo build --release -q -p model-claude-sdk --bin model-claude-sdk
    cargo build --release -q -p mcp-bridge -p agent-cli
    for dir in proc-plugins/*/; do
      name=$(basename "$dir")
      mkdir -p "plugins-dist/$name"
      cp "$dir/pdh-plugin.toml" "target/release/$name" "plugins-dist/$name/"
      if [ -f "$dir/config.schema.json" ]; then cp "$dir/config.schema.json" "plugins-dist/$name/"; fi
      echo "plugins-dist/$name"
    done
    # Script process plugins: copied as they are.
    for dir in plugins-proc/*/; do
      name=$(basename "$dir")
      rm -rf "plugins-dist/$name" && cp -R "$dir" "plugins-dist/$name"
      echo "plugins-dist/$name"
    done

# Run the agent on the sample repo with the scripted model (no API key)
dev: plugins
    #!/usr/bin/env bash
    set -euo pipefail
    ws=$(mktemp -d) && cp -R fixtures/sample-repo/. "$ws"
    cargo run -q -p pdh-daemon -- run --profile profiles/mock.toml --workspace "$ws" --yes "Fix the failing test"
