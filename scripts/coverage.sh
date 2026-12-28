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
# Inspect caller flags so we never duplicate --locked/--no-clean and so
# build- or instrumentation-affecting flags invalidate the warm stamp.
has_locked=0
has_no_clean=0
build_flags=
skip_next=0
after_sep=0
for arg in "$@"; do
    if [ "$after_sep" -eq 1 ]; then
        continue
    fi
    if [ "$skip_next" -eq 1 ]; then
        skip_next=0
        continue
    fi
    case "$arg" in
        --)
            after_sep=1
            ;;
        --locked)
            has_locked=1
            ;;
        --no-clean)
            has_no_clean=1
            ;;
        --json | --lcov | --cobertura | --codecov | --text | --html | --open | \
        --summary-only | --show-missing-lines | --no-report | --quiet | -q | \
        --verbose | -v | -vv | -vvv | --offline | --frozen)
            ;;
        --output-path | --output-dir | --color | \
        --fail-under-functions | --fail-under-lines | --fail-under-regions | \
        --ignore-filename-regex)
            skip_next=1
            ;;
        --output-path=* | --output-dir=* | --color=* | \
        --fail-under-functions=* | --fail-under-lines=* | --fail-under-regions=* | \
        --ignore-filename-regex=*)
            ;;
        *)
            build_flags="${build_flags}${arg}
"
            ;;
    esac
done

stamp="$CARGO_LLVM_COV_TARGET_DIR/.steward-coverage-inputs"
inputs=$(
    cksum Cargo.lock Cargo.toml rust-toolchain.toml
    "${RUSTC:-rustc}" -vV
    cargo llvm-cov --version
    printf '%s\n' tests/*.rs "${RUSTFLAGS:-}" "${CARGO_ENCODED_RUSTFLAGS:-}" \
        "${CARGO_BUILD_TARGET:-}" "$build_flags" |
        cksum
)
warm=0
if [ -f "$stamp" ] && [ "$(cat "$stamp")" = "$inputs" ]; then
    warm=1
    cargo llvm-cov clean --locked --profraw-only
    if [ "$has_no_clean" -eq 0 ]; then
        set -- --no-clean "$@"
    fi
elif [ "$has_no_clean" -eq 1 ]; then
    cargo llvm-cov clean --locked --profraw-only
fi
if [ "$has_locked" -eq 0 ]; then
    set -- --locked "$@"
fi

# Invalidate before starting without pre-creating the target dir (Cargo only
# writes CACHEDIR.TAG and Time Machine exclusions when it creates it itself).
rm -f "$stamp"
# The tests start the CLI hundreds of times. LLVM merges counters in
# a small per-binary pool instead of writing one profile per process.
export LLVM_PROFILE_FILE_NAME='cargo-steward-%4m.profraw'
cargo llvm-cov "$@"
if [ "$warm" -eq 1 ] || [ "$has_no_clean" -eq 0 ]; then
    mkdir -p "$CARGO_LLVM_COV_TARGET_DIR"
    printf '%s\n' "$inputs" > "$stamp"
fi
