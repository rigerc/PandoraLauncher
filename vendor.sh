#!/usr/bin/env bash
# Regenerates vendor/ from Cargo.toml and Cargo.lock, then checks that the workspace builds offline.
# If a git dependency's url or rev changed, update .cargo/config.toml with the output of cargo vendor.
set -euo pipefail
cd "$(dirname "$0")"

cargo vendor
cp -r ./vendor/gpui-component-assets ./vendor/assets
cargo check --workspace --locked --offline
