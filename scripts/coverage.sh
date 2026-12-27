#!/bin/sh
# Keep Cargo's instrumented build warm, but count only this run's tests.
set -eu
cd "$(dirname "$0")/.."

# A dependency or toolchain update can leave two differently hashed test
# binaries in deps/. llvm-cov reports both, even with fresh counters.
if [ -z "${CARGO_LLVM_COV_TARGET_DIR:-}" ]; then
    target=$(cargo metadata --locked --format-version 1 --no-deps |
        python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
    export CARGO_LLVM_COV_TARGET_DIR="$target/llvm-cov-target"
fi
stamp="$CARGO_LLVM_COV_TARGET_DIR/.steward-coverage-inputs"
inputs=$(
    cksum Cargo.lock Cargo.toml rust-toolchain.toml
    rustc -vV
    cargo llvm-cov --version
    printf '%s\n' tests/*.rs "${RUSTFLAGS:-}" "${CARGO_ENCODED_RUSTFLAGS:-}" "${CARGO_BUILD_TARGET:-}" |
        cksum
)
if [ -f "$stamp" ] && [ "$(cat "$stamp")" = "$inputs" ]; then
    cargo llvm-cov clean --locked --profraw-only
    set -- --no-clean "$@"
fi

# Invalidate before starting so an interrupted rebuild leaves no warm stamp.
mkdir -p "$CARGO_LLVM_COV_TARGET_DIR"
: > "$stamp"
# The tests start the CLI hundreds of times. LLVM merges counters in
# a small per-binary pool instead of writing one profile per process.
export LLVM_PROFILE_FILE_NAME='cargo-steward-%4m.profraw'
cargo llvm-cov --locked "$@"
printf '%s\n' "$inputs" > "$stamp"
