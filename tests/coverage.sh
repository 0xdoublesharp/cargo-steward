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
if [ "$2" = --locked ]; then exit "${TEST_STATUS:-0}"; fi
EOF
printf '#!/bin/sh\necho rustc-test\n' > rustc
chmod +x cargo rustc

fresh='llvm-cov --locked --json'
warm='llvm-cov clean --locked --profraw-only
llvm-cov --locked --no-clean --json'
run() {
    sh scripts/coverage.sh --json
}
test "$(run)" = "$fresh"
test "$(run)" = "$warm"
echo '# changed dependency' >> Cargo.lock
test "$(run)" = "$fresh"
touch tests/another.rs
test "$(run)" = "$fresh"
test "$(run)" = "$warm"
if TEST_STATUS=1 run >/dev/null; then
    exit 1
fi
test "$(run)" = "$fresh"
