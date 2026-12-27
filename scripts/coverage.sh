#!/bin/sh
# Keep Cargo's instrumented build warm, but count only this run's tests.
set -eu
cd "$(dirname "$0")/.."

cargo llvm-cov clean --locked --profraw-only
# Many tests start the CLI hundreds of times. LLVM merges counters in
# a small per-binary pool instead of writing one profile per process.
export LLVM_PROFILE_FILE_NAME='cargo-steward-%4m.profraw'
exec cargo llvm-cov --locked --no-clean "$@"
