#!/bin/sh
# Runs the checks a compiler change needs before it is done:
#   - the workspace tests;
#   - the macro-library tests, which a plain `cargo test` leaves out;
#   - the expansion comparison against the saved baseline.
#
# usage: verify.sh
#
# The tests run alongside the comparison, which uses a copy of the release
# binary. The expansion baseline is target/verify/expansion-base (override
# with STAPLE_EXPANSION_BASE), a `compare-expansion.py capture` of the commit
# the comparison is made against.
#
# Results go to target/verify/results; summary.txt holds one line per check.
set -eu

script_directory=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cd "$script_directory/.."

if [ $# -gt 0 ]; then
    echo "usage: verify.sh" >&2
    exit 2
fi

root=target/verify
out=$root/results
base=${STAPLE_EXPANSION_BASE:-$root/expansion-base}
if [ ! -d "$base" ]; then
    echo "no expansion baseline at $base; capture one with" >&2
    echo "  python3 scripts/compare-expansion.py capture $base --staple <baseline staple>" >&2
    exit 2
fi
rm -rf "$out"
mkdir -p "$out"
summary=$out/summary.txt
: > "$summary"

cargo build --release --bin staple
cp target/release/staple "$out/staple"
binary=$out/staple

tests() {
    status=0
    cargo test --release --workspace --no-fail-fast > "$out/tests.log" 2>&1 || status=$?
    awk -v status="$status" '/test result/ { passed += $4; failed += $6 }
        END { print "workspace tests: " passed " passed, " failed " failed (exit " status ")" }' \
        "$out/tests.log" > "$out/tests.summary"
    status=0
    sh scripts/test-macro-libraries.sh > "$out/macro-libraries.log" 2>&1 || status=$?
    awk -v status="$status" '/test result/ { passed += $4; failed += $6 }
        END { print "macro-library tests: " passed " passed, " failed " failed (exit " status ")" }' \
        "$out/macro-libraries.log" >> "$out/tests.summary"
}

comparison() {
    python3 scripts/compare-expansion.py capture "$out/expansion" --staple "$binary" \
        > "$out/expansion.log" 2>&1 || true
    python3 scripts/compare-expansion.py compare "$base" "$out/expansion" >> "$out/expansion.log" 2>&1 || true
    {
        grep '^DIFF' "$out/expansion.log" || true
        grep 'Expansion gate' "$out/expansion.log" || echo "expansion comparison: no result, see expansion.log"
    } > "$out/comparison.summary"
}

tests &
tests_pid=$!
comparison
wait "$tests_pid" || true
cat "$out/tests.summary" "$out/comparison.summary" >> "$summary"
cat "$summary"
