#!/usr/bin/env bash
# Builds `flux_web.wasm` and runs the repository's programs on it in Node:
# output, exit status, and errors must be those of `flux run`. Takes ~1 min
# after a change; needs Node and `rustup target add wasm32-unknown-unknown`.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build -q --locked --release -p flux_cli
scripts/build-web.sh
cargo build -q --locked --release -p flux_web --example pack

wasm=target/release/flux_web.wasm
node flux_web/js/page_test.mjs target/release/flux "$wasm"
# binary_trees takes long and shows nothing the others do not.
git ls-files '*.fl' | grep -v '^comparison/compute/binary_trees' |
    xargs node flux_web/js/compare.mjs target/release/flux target/release/examples/pack "$wasm"
