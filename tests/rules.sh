#!/usr/bin/env bash
# The gate for a change to the rule packs.
#
#   1. Every shipped pack is checked against the format's schema by a
#      validator that shares no code with the daemon.
#   2. `wident lint` loads the shipped packs the way the daemon does: none
#      refused, nothing conflicting.
#   3. Every pack that must be refused is refused, and the refusal says why.
#   4. The one wrongness only the schema catches is caught by it: an app
#      rule that carries dwell_ms, which the daemon's loader takes from
#      the file and then silently ignores on a name rule — and the same
#      pack passes a copy of the schema with that restriction relaxed,
#      which says the validator itself is not a rubber stamp.
#
# The tool is $WIDENT, else the one `just build` put into ./build-out/.
# The validator is the `check-jsonschema` program, or the module of that
# name in python3.

set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
wident="${WIDENT:-$root/build-out/wident}"
schema="$root/rules.d/schema/rulepack.schema.json"
invalid="$root/tests/fixtures/rules/invalid"
expected="$root/tests/fixtures/rules/expected.txt"
dwell_pack="$root/tests/fixtures/rules/schema/app-rule-with-dwell-ms.json"
passed=0
failed=0
details="$(mktemp)"
relaxed="$(mktemp)"
trap 'rm -f "$details" "$relaxed"' EXIT

# check <what> <command...>: counts the command's success, and keeps what it
# said for the report.
check() {
    local what=$1
    shift
    if "$@" >"$details" 2>&1; then
        passed=$((passed + 1))
        echo "PASS $what"
    else
        failed=$((failed + 1))
        echo "FAIL $what"
        sed 's/^/       /' "$details"
    fi
}

if [ ! -x "$wident" ]; then
    echo "tests/rules.sh: $wident is not there; build it first (just build)" >&2
    exit 1
fi

# The schema validator: the check-jsonschema program, or the module of that
# name in python3. Without it the first check cannot be made, and the gate
# does not pretend otherwise.
if command -v check-jsonschema >/dev/null 2>&1; then
    validate=(check-jsonschema)
elif python3 -c 'import check_jsonschema' >/dev/null 2>&1; then
    validate=(python3 -m check_jsonschema)
else
    echo "tests/rules.sh: check-jsonschema is not installed (pip install check-jsonschema)" >&2
    exit 1
fi

for pack in "$root"/rules.d/*.json; do
    check "schema $(basename "$pack")" "${validate[@]}" --schemafile "$schema" "$pack"
done

check "the shipped packs load" "$wident" lint --rules-dir "$root/rules.d"
if "$wident" lint --rules-dir "$root/rules.d" | grep -q '0 refused, 0 conflict(s)'; then
    passed=$((passed + 1))
    echo "PASS nothing is refused and nothing conflicts"
else
    failed=$((failed + 1))
    echo "FAIL nothing is refused and nothing conflicts"
fi

while IFS= read -r line; do
    case "$line" in ''|'#'*) continue ;; esac
    pack="${line%%:*}"
    needle="${line#*: }"
    if "$wident" lint --pack "$invalid/$pack" >"$details" 2>&1; then
        failed=$((failed + 1))
        echo "FAIL $pack is refused"
        sed 's/^/       /' "$details"
    elif grep -qF -- "$needle" "$details"; then
        passed=$((passed + 1))
        echo "PASS $pack is refused for: $needle"
    else
        failed=$((failed + 1))
        echo "FAIL $pack is refused, but not with: $needle"
        grep '^refused' "$details" | sed 's/^/       /'
    fi
done <"$expected"

# The schema is the only guard on the door the loader leaves open. The
# relaxed copy is written from the real one, so it stays with it: an app
# rule that may carry what it does not declare, which is exactly the
# restriction dwell_ms breaks.
python3 -I - "$schema" "$relaxed" <<'RELAX'
import json, sys

with open(sys.argv[1]) as source:
    pack_schema = json.load(source)
del pack_schema["$defs"]["appRule"]["additionalProperties"]
with open(sys.argv[2], "w") as sink:
    json.dump(pack_schema, sink, indent=1)
RELAX

if "${validate[@]}" --schemafile "$schema" "$dwell_pack" >"$details" 2>&1; then
    failed=$((failed + 1))
    echo "FAIL the schema refuses dwell_ms on an app rule"
    sed 's/^/       /' "$details"
else
    passed=$((passed + 1))
    echo "PASS the schema refuses dwell_ms on an app rule"
fi
check "the schema relaxed to allow undeclared properties passes the same pack" \
    "${validate[@]}" --schemafile "$relaxed" "$dwell_pack"
check "the loader takes the pack that only the schema refuses" "$wident" lint --pack "$dwell_pack"

echo "rules: $passed passed, $failed failed"
[ "$failed" -eq 0 ]
