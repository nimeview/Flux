#!/usr/bin/env bash
# Builds `flux_web.wasm`, which runs Flux programs in a browser, and puts it
# beside the `flux` programs built here, where `flux build --target web` and
# `flux serve` look for it. Needs `rustup target add wasm32-unknown-unknown`.
set -euo pipefail
cd "$(dirname "$0")/.."

# Panic messages name source files; a page must not name the builder's folders.
export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS="\
    --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo \
    --remap-path-prefix=$PWD=flux"
cargo build -q --locked --profile web --target wasm32-unknown-unknown -p flux_web
wasm=target/wasm32-unknown-unknown/web/flux_web.wasm
for dir in target/debug target/release target/dist; do
    if [[ -d "$dir" ]]; then cp "$wasm" "$dir/"; fi
done
printf 'flux_web.wasm: %s KB, %s KB in gzip\n' \
    "$(($(wc -c <"$wasm") / 1000))" "$(($(gzip -9c "$wasm" | wc -c) / 1000))"
