#!/usr/bin/env bash
# Builds `flux_web.wasm` and runs the repository's programs on it in Node:
# output, exit status, and errors must be those of `flux run`. Takes ~1 min
# after a change; needs Node and `rustup target add wasm32-unknown-unknown`.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build -q --locked --profile web --target wasm32-unknown-unknown -p flux_web
cargo build -q --locked --release -p flux_cli
cargo build -q --locked --release -p flux_web --example pack

wasm=target/wasm32-unknown-unknown/web/flux_web.wasm
printf 'flux_web.wasm: %s KB, %s KB in gzip\n' \
    "$(($(wc -c <"$wasm") / 1000))" "$(($(gzip -9c "$wasm" | wc -c) / 1000))"
# binary_trees takes long and shows nothing the others do not.
git ls-files '*.fl' | grep -v '^comparison/compute/binary_trees' |
    xargs node flux_web/js/compare.mjs target/release/flux target/release/examples/pack "$wasm"
