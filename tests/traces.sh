#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# traces.sh — replays every recorded trace and wants the profiles frozen in
# its expected file again.
#
#   tests/traces.sh [--metrics]
#
# A change to the rules or to the state machine must not change what a
# recorded session amounts to, unless it is meant to: then the expected
# file is captured again, by hand, after looking at what changed and why.
#
# With --metrics each trace is also measured against its labels and the
# pass lines decide: a replay that breaks one of them fails here, even
# when the profiles are the ones frozen in the expected file. The latency
# is held to two lines: identity and attention answers within 500 ms,
# behaviour answers within 1500 ms, since those follow from what the
# subject has been doing and take longer by construction.
#
# The tool is $WIDENT, else the one `just build` put into ./build-out/.

set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WIDENT="${WIDENT:-$ROOT/build-out/wident}"
METRICS=no
[ "${1:-}" = "--metrics" ] && METRICS=yes

if [ ! -x "$WIDENT" ]; then
    echo "traces.sh: $WIDENT is not there; build it first (just build)"
    exit 1
fi

WORK="$(mktemp -d /tmp/wident-traces-XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

passed=0
failed=0
for trace in "$ROOT"/tests/traces/*.jsonl; do
    name="$(basename "$trace" .jsonl)"
    labels="$ROOT/tests/traces/$name.labels.json"
    expected="$ROOT/tests/traces/$name.expected.json"
    echo "$name"
    if [ ! -f "$labels" ] || [ ! -f "$expected" ]; then
        echo "  FAIL: no labels file or no expected file"
        failed=$((failed + 1))
        continue
    fi
    good=yes
    if [ "$METRICS" = yes ]; then
        if "$WIDENT" replay "$trace" --rules-dir "$ROOT/rules.d" --metrics --labels "$labels" >"$WORK/metrics" 2>&1; then
            echo "  PASS: the pass lines hold"
        else
            echo "  FAIL: a pass line is broken"
            good=no
        fi
        grep -E '^\[(PASS|FAIL)\]|^latency' "$WORK/metrics" | sed 's/^/    /'
    fi
    if "$WIDENT" replay "$trace" --rules-dir "$ROOT/rules.d" --labels "$labels" --expected "$expected" >"$WORK/compared" 2>&1; then
        echo "  PASS: as expected"
    else
        echo "  FAIL: not as expected"
        sed 's/^/    /' "$WORK/compared" | head -n 12
        good=no
    fi
    if [ "$good" = yes ]; then
        passed=$((passed + 1))
    else
        failed=$((failed + 1))
    fi
done

echo
echo "traces: $passed passed, $failed failed"
[ "$failed" -eq 0 ]
