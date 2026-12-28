#!/bin/sh
# Exercise the coverage cache policy without compiling a second workspace.
set -eu
cd "$(dirname "$0")/.."
fixture=$(mktemp -d "${TMPDIR:-${RUNNER_TEMP:?set TMPDIR}}/steward-cov.XXXXXXXX")
trap 'rm -rf "$fixture"' EXIT
mkdir "$fixture/scripts" "$fixture/tests"
cp scripts/coverage.sh "$fixture/scripts/"
cp Cargo.toml Cargo.lock rust-toolchain.toml "$fixture/"
cd "$fixture"
export PATH="$fixture:$PATH" CARGO_LLVM_COV_TARGET_DIR="$fixture/output"
cat > cargo <<'EOF'
#!/bin/sh
echo "$*"
if [ "$2" = --locked ]; then
    if [ "${REQUIRE_UNCREATED:-0}" = 1 ] && [ -e "$CARGO_LLVM_COV_TARGET_DIR" ]; then
        echo "target dir was created before cargo ran" >&2
        exit 2
    fi
    exit "${TEST_STATUS:-0}"
fi
EOF
printf '#!/bin/sh\necho rustc-test\n' > rustc
printf '#!/bin/sh\necho rustc-alt\n' > alt-rustc
chmod +x cargo rustc alt-rustc

fresh='llvm-cov --locked --json'
warm='llvm-cov clean --locked --profraw-only
llvm-cov --locked --no-clean --json'
run() {
    sh scripts/coverage.sh "$@"
}
test "$(REQUIRE_UNCREATED=1 run --json)" = "$fresh"
test "$(run --json)" = "$warm"
# Report-only flags keep the warm build.
test "$(run --html)" = 'llvm-cov clean --locked --profraw-only
llvm-cov --locked --no-clean --html'
# Caller-supplied --locked and --no-clean are not duplicated.
test "$(run --locked --no-clean --json)" = 'llvm-cov clean --locked --profraw-only
llvm-cov --locked --no-clean --json'
# Build/instrumentation flags and RUSTC changes force a clean rebuild.
test "$(run --branch --json)" = 'llvm-cov --locked --branch --json'
test "$(run --json)" = "$fresh"
test "$(RUSTC="$fixture/alt-rustc" run --json)" = "$fresh"
test "$(run --json)" = "$fresh"
echo '# changed dependency' >> Cargo.lock
test "$(run --json)" = "$fresh"
touch tests/another.rs
test "$(run --json)" = "$fresh"
test "$(run --json)" = "$warm"
# An explicit --no-clean when cold cleans profraws without stamping as clean.
echo '# another dependency' >> Cargo.lock
test "$(run --no-clean --json)" = 'llvm-cov clean --locked --profraw-only
llvm-cov --locked --no-clean --json'
test "$(run --json)" = "$fresh"
if TEST_STATUS=1 run --json >/dev/null; then
    exit 1
fi
test "$(run --json)" = "$fresh"
