#!/bin/sh
# Runs the checks a change to the macro engines needs, in two tiers.
#
# usage: verify.sh quick [--only REGEX] [--since REF]
#        verify.sh full  [--refresh-sources]
#
# quick, for a fix within a task:
#   - the workspace tests and the macro-library tests;
#   - the expansion comparison against the saved baseline;
#   - the closure check, only when the expander or the standard library
#     changed since REF (default HEAD, so the uncommitted changes);
#   - the engine comparison on the inputs whose name matches REGEX, if given.
# full, at the end of a task: all of the above, the closure check always, and
# the engine comparison on every input (the standard library one at a time).
#
# The tests run alongside the comparisons, which use a copy of the release
# binary. The engine comparison reads the integration tests' sources from
# target/verify/test-sources, dumped again when a file under
# staple-compiler/tests is newer than the last dump, or with
# --refresh-sources. The expansion baseline is target/verify/expansion-base
# (override with STAPLE_EXPANSION_BASE), a `compare-expansion.py capture` of
# the commit the comparison is made against.
#
# Results go to target/verify/<tier>; summary.txt holds one line per check.
set -eu

script_directory=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cd "$script_directory/.."

tier=${1:-}
case "$tier" in
quick | full) shift ;;
*)
    echo "usage: verify.sh quick [--only REGEX] [--since REF] | full [--refresh-sources]" >&2
    exit 2
    ;;
esac
only=
since=HEAD
refresh=0
while [ $# -gt 0 ]; do
    case "$1" in
    --only) only=$2; shift 2 ;;
    --since) since=$2; shift 2 ;;
    --refresh-sources) refresh=1; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

root=target/verify
out=$root/$tier
sources=$root/test-sources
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

# The comparisons need the tests' sources before the tests start rebuilding.
if [ "$tier" = full ] || [ -n "$only" ]; then
    if [ "$refresh" = 1 ] || [ ! -f "$sources/.stamp" ] \
        || [ -n "$(find staple-compiler/tests -newer "$sources/.stamp" -type f | head -1)" ]; then
        rm -rf "$sources"
        mkdir -p "$sources"
        # Failing tests still load their sources; the comparison is what matters.
        STAPLE_SOURCE_DUMP=$PWD/$sources cargo test --quiet --release -p staple-compiler \
            --test '*' --no-fail-fast > "$out/dump.log" 2>&1 || true
        touch "$sources/.stamp"
    fi
fi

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

comparisons() {
    python3 scripts/compare-expansion.py capture "$out/expansion" --staple "$binary" \
        > "$out/expansion.log" 2>&1 || true
    python3 scripts/compare-expansion.py compare "$base" "$out/expansion" >> "$out/expansion.log" 2>&1 || true
    {
        grep '^DIFF' "$out/expansion.log" || true
        grep 'Expansion gate' "$out/expansion.log" || echo "expansion comparison: no result, see expansion.log"
    } > "$out/comparisons.summary"

    run_closures=1
    if [ "$tier" = quick ] && ! git diff --name-only "$since" -- \
        staple-compiler/src/macro_expand.rs staple-compiler/src/macro_expand stdlib | grep -q .; then
        run_closures=0
    fi
    if [ "$run_closures" = 1 ]; then
        status=0
        python3 scripts/check-macro-closures.py --mode all --staple "$binary" \
            > "$out/closures.log" 2>&1 || status=$?
        echo "closure check (exit $status): $(tail -1 "$out/closures.log")" >> "$out/comparisons.summary"
    else
        echo "closure check: skipped, no expander or stdlib change since $since" >> "$out/comparisons.summary"
    fi

    if [ "$tier" = full ]; then
        python3 scripts/compare-engines.py --staple "$binary" --only '^stdlib/' --jobs 1 \
            --out "$out/engines-stdlib" > "$out/engines-stdlib.log" 2>&1 || true
        python3 scripts/compare-engines.py --staple "$binary" --test-sources "$sources" \
            --only '^(?!stdlib/)' --out "$out/engines" > "$out/engines.log" 2>&1 || true
        for log in engines-stdlib engines; do
            grep '^Engines:\|could not be run' "$out/$log.log" | sed "s/^/$log: /" >> "$out/comparisons.summary" \
                || echo "$log: no result, see $log.log" >> "$out/comparisons.summary"
        done
    elif [ -n "$only" ]; then
        # Standard library inputs share one closure-library cache, so they run
        # one at a time, as in the full tier.
        jobs=
        case "$only" in *stdlib*) jobs="--jobs 1" ;; esac
        # shellcheck disable=SC2086
        python3 scripts/compare-engines.py --staple "$binary" --test-sources "$sources" \
            --only "$only" $jobs --out "$out/engines" > "$out/engines.log" 2>&1 || true
        grep '^DIFF\|^Engines:\|could not be run' "$out/engines.log" >> "$out/comparisons.summary" \
            || echo "engines: no result, see engines.log" >> "$out/comparisons.summary"
    else
        echo "engine comparison: skipped, no --only given" >> "$out/comparisons.summary"
    fi
}

tests &
tests_pid=$!
comparisons
wait "$tests_pid" || true
cat "$out/tests.summary" "$out/comparisons.summary" >> "$summary"
cat "$summary"
