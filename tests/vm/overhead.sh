#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# overhead.sh — what the daemon costs, from its own figures and from what
# the kernel says about it.
#
#   tests/vm/overhead.sh idle            ten minutes of an idle system
#   tests/vm/overhead.sh interactive     fifteen minutes of the scenarios
#   tests/vm/overhead.sh stress <kind>   one storm of processes
#   tests/vm/overhead.sh <seconds>       the same figures, judged by nobody
#
# It reads the daemon's figures over the bus at the start and at the end,
# and crosses them with the kernel's: the third field of
# /proc/<pid>/schedstat says how often the daemon ran on a CPU, the
# voluntary context switches count its wake-ups, VmRSS is what it keeps in
# memory and VmHWM the most it kept.
#
# The workload is part of the mode. Nothing runs while the system is idle,
# and nothing else should: the machine is left alone. The scenarios
# (scenarios.sh) run round after round while interactive measures, as many
# rounds as fit. Stress is one storm of storm.sh's `kind` — fork, exec-same
# or exec-distinct — in a fenced scope of its own, of at most STORM_CAP
# processes (2000 unless said), from its start to its end; the daemon is
# then given three seconds to finish what the storm left in flight, so the
# figures cover the storm whole and nothing after it. A mode whose workload
# did not happen fails.
#
# The pass lines are the first values:
#   idle          no timer fires; CPU time grows by at most 1.8 s; RSS at
#                 most 12 MB
#   interactive   the scenarios ran (at least 300 process events); at most
#                 0.3 % of one CPU on average; at most 6 file reads per
#                 reading of a cgroup; no process events lost
#   stress        the storm ran to its cap; the daemon was told of every
#                 process of it; at most 100 µs of CPU time per process
#                 event the kernel announced, which is 5 % of one CPU at
#                 500 events a second; no process events lost
#
# The daemon is the service SERVICE (kleinia-widentd.service unless said),
# asked for through SYSTEMCTL (systemctl unless said — `systemctl --user`
# for a daemon the user runs); WIDENT_PID names its process instead. Its
# figures come from WIDENT (wident unless said) on the system bus, or on
# the bus at WIDENT_BUS_ADDRESS.
#
# The scenarios are SCENARIOS, else S1 S2 S3 S4 S5 S6 S9. A storm has
# STORM_WORKERS process starters (2 unless said) and may take STORM_LIMIT
# seconds (120 unless said). What was measured is also written, whole, to
# the file OVERHEAD_JSON_OUT names, when it names one.

set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
WIDENT="${WIDENT:-wident}"
SERVICE="${SERVICE:-kleinia-widentd.service}"
SYSTEMCTL="${SYSTEMCTL:-systemctl}"
SCENARIOS="${SCENARIOS:-S1 S2 S3 S4 S5 S6 S9}"
STORM_WORKERS="${STORM_WORKERS:-2}"
STORM_CAP="${STORM_CAP:-2000}"
STORM_LIMIT="${STORM_LIMIT:-120}"
# What one round of the scenarios takes at the most, with room to spare.
ROUND=330
# How long the daemon is given after a storm to finish what it left in
# flight.
SETTLE=3

STORM_KIND="exec-same"
case "${1:-}" in
    idle) MODE=idle; WAIT=600 ;;
    interactive) MODE=interactive; WAIT=900 ;;
    stress)
        MODE=stress
        STORM_KIND="${2:-exec-same}"
        case "$STORM_KIND" in
            fork|exec-same|exec-distinct) ;;
            *) echo "usage: tests/vm/overhead.sh stress fork | exec-same | exec-distinct" >&2; exit 2 ;;
        esac
        ;;
    ''|*[!0-9]*) echo "usage: tests/vm/overhead.sh idle | interactive | stress [fork|exec-same|exec-distinct] | <seconds>" >&2; exit 2 ;;
    *) MODE=report; WAIT="$1" ;;
esac

# systemctl — the manager the daemon's service is under.
systemctl() { command $SYSTEMCTL "$@"; }

if [ -n "${WIDENT_PID:-}" ]; then
    pid="$WIDENT_PID"
else
    pid="$(systemctl show -p MainPID --value "$SERVICE")"
fi
[ -n "$pid" ] && [ "$pid" != 0 ] || { echo "overhead: the daemon is not the service $SERVICE" >&2; exit 2; }

WIDENT_ARGS=(stats --json)
[ -n "${WIDENT_BUS_ADDRESS:-}" ] && WIDENT_ARGS+=(--bus-address="$WIDENT_BUS_ADDRESS")

WORK="$(mktemp -d /tmp/wident-overhead-XXXXXX)"
WORKLOAD_PID=""
storm_status=0

cleanup()
{
    [ -n "$WORKLOAD_PID" ] && kill "$WORKLOAD_PID" >/dev/null 2>&1
    if [ "$MODE" = stress ]; then
        command systemctl --user stop "wident-storm-$STORM_KIND.scope" >/dev/null 2>&1
    elif [ "$MODE" = interactive ]; then
        command systemctl --user stop wident-interactive.scope >/dev/null 2>&1
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

# The fence every workload runs behind: at most 256 MiB of memory and no
# swap, and an end by timeout (hard-killed two seconds after) even if the
# workload itself hangs.
FENCE=(-p MemoryMax=256M -p MemorySwapMax=0)

# interactive_workload — the scenarios in the background, one round after
# the other, as long as a whole round still fits into the measurement.
interactive_workload()
{
    local rounds_until=$((SECONDS + WAIT - ROUND))
    systemd-run --user --scope "${FENCE[@]}" --quiet --unit=wident-interactive \
        timeout -k 2 "$((WAIT + ROUND))" \
        bash -c "while [ \$SECONDS -lt $rounds_until ]; do bash '$HERE/scenarios.sh' $SCENARIOS; done" &
    WORKLOAD_PID=$!
}

# figures — the daemon's figures and the kernel's, as one JSON line.
figures()
{
    SCHEDSTAT="$(awk '{print $3}' "/proc/$pid/schedstat")" \
    SWITCHES="$(awk '/^voluntary_ctxt_switches/ {print $2}' "/proc/$pid/status")" \
    RSS="$(awk '/VmRSS/ {print $2}' "/proc/$pid/status")" \
    PEAK="$(awk '/VmHWM/ {print $2}' "/proc/$pid/status")" \
    python3 -I - "$("$WIDENT" "${WIDENT_ARGS[@]}")" <<'FIGURES'
import json, os, sys

stats = json.loads(sys.argv[1])
stats["schedstat_runs"] = int(os.environ["SCHEDSTAT"])
stats["wakeups_kernel"] = int(os.environ["SWITCHES"])
stats["rss_kib"] = int(os.environ["RSS"])
stats["rss_peak_kib"] = int(os.environ["PEAK"])
print(json.dumps(stats, sort_keys=True))
FIGURES
}

# Process events the daemon was told of: forks, execs and exits of the
# storm's own processes, and of everything else that ran meanwhile.
storm_started=0
before="$(figures)"
started="$EPOCHREALTIME"
case "$MODE" in
    interactive)
        interactive_workload
        sleep "$WAIT"
        ;;
    stress)
        systemd-run --user --scope "${FENCE[@]}" --quiet --unit="wident-storm-$STORM_KIND" \
            timeout -k 2 "$STORM_LIMIT" \
            env SERVICE="$SERVICE" SYSTEMCTL="$SYSTEMCTL" \
            bash "$HERE/storm.sh" "$((STORM_LIMIT - 10))" "$STORM_WORKERS" "$STORM_CAP" "$STORM_KIND" >"$WORK/storm.log" 2>&1 ||
            storm_status=$?
        cat "$WORK/storm.log"
        storm_started="$(awk '/^storm: a starter started/ { total += $NF } END { print total + 0 }' "$WORK/storm.log")"
        sleep "$SETTLE"
        ;;
    *)
        sleep "$WAIT"
        ;;
esac
after="$(figures)"
elapsed="$(awk -v from="$started" -v to="$EPOCHREALTIME" 'BEGIN { printf "%.3f", to - from }')"

report_status=0
BEFORE="$before" AFTER="$after" ELAPSED="$elapsed" MODE="$MODE" STORM_KIND="$STORM_KIND" \
STORM_CAP="$STORM_CAP" STORM_WORKERS="$STORM_WORKERS" STORM_STARTED="$storm_started" \
OVERHEAD_JSON_OUT="${OVERHEAD_JSON_OUT:-}" \
python3 -I <<'REPORT' || report_status=$?
import json
import os
import sys

before = json.loads(os.environ["BEFORE"])
after = json.loads(os.environ["AFTER"])
elapsed = float(os.environ["ELAPSED"])
mode = os.environ["MODE"]
storm_kind = os.environ["STORM_KIND"]


def grew(key):
    return after.get(key, 0) - before.get(key, 0)


def counts_grew(key):
    earlier = before.get(key, {})
    return {name: after.get(key, {}).get(name, 0) - earlier.get(name, 0) for name in earlier | after.get(key, {})}


def share(key):
    return grew(key) / (elapsed * 1e6)


def process_events():
    return after["events_by_source"].get("procconn", 0) - before["events_by_source"].get("procconn", 0)


def said(counts):
    return ", ".join(f"{name} {count}" for name, count in sorted(counts.items()) if count) or "none"


by_source = counts_grew("events_by_source")
by_kind = counts_grew("events_by_kind")
announced = counts_grew("connector_events_by_kind")
readings = grew("samples")
per_reading = grew("sample_file_reads") / readings if readings else 0.0
identity = grew("identity_reads")
per_identity = grew("identity_file_reads") / identity if identity else 0.0
events = grew("events_total")

measured = [
    ("seconds measured", f"{elapsed:.1f}"),
    ("CPU time", f"{grew('process_cpu_time_us') / 1e6:.3f} s, {100 * share('process_cpu_time_us'):.3f} % of one CPU; children {grew('child_cpu_time_us') / 1e6:.3f} s"),
    ("runs on a CPU", f"{grew('schedstat_runs')} by the kernel's count ({before['schedstat_runs']} to {after['schedstat_runs']})"),
    ("wake-ups", f"{grew('voluntary_ctxt_switches')} by the daemon's count, {grew('wakeups_kernel')} by the kernel's"),
    ("timers fired", f"{grew('timers_fired')}"),
    ("file reads", f"{grew('file_reads')}, {grew('file_read_bytes')} bytes"),
    ("readings of cgroups", f"{readings}, {per_reading:.2f} files each"),
    ("identity reads", f"{identity}, {per_identity:.2f} files each; environments {grew('environ_reads')}, command lines {grew('cmdline_reads')}"),
    ("pid file descriptors opened", f"{grew('pidfd_opens')}"),
    ("DRM descriptor tables walked", f"{grew('drm_scans')}; GPU counter readings {grew('drm_samples')}"),
    ("evaluations", f"{grew('evaluations')} (name layer {grew('name_match_runs')}, behaviour layers {grew('behaviour_match_runs')})"),
    ("events", f"{events}, {events / elapsed:.1f} a second; lost process events {grew('procconn_gaps')}"),
    ("events by source", said(by_source)),
    ("events by kind", said(by_kind)),
    ("process events announced by the kernel", said(announced)),
    ("D-Bus signals", f"{grew('signals_emitted')}"),
    ("RSS", f"{after['rss_kib'] / 1024:.1f} MB, was {before['rss_kib'] / 1024:.1f} MB, at most {after['rss_peak_kib'] / 1024:.1f} MB"),
]
verdicts = []
if mode == "idle":
    verdicts.append(("no timer fires", grew("timers_fired") == 0, f"{grew('timers_fired')} fired"))
    verdicts.append(("CPU grows by at most 1.8 s", grew("process_cpu_time_us") <= 1_800_000, f"{grew('process_cpu_time_us') / 1e6:.3f} s"))
    verdicts.append(("RSS at most 12 MB", after["rss_kib"] <= 12 * 1024, f"{after['rss_kib'] / 1024:.1f} MB"))
if mode == "interactive":
    verdicts.append(("the scenarios ran: at least 300 process events", process_events() >= 300, f"{process_events()} process events"))
    verdicts.append(("at most 0.3 % of one CPU", share("process_cpu_time_us") <= 0.003, f"{100 * share('process_cpu_time_us'):.3f} %"))
    verdicts.append(("at most 6 file reads per reading of a cgroup", readings > 0 and per_reading <= 6.0, f"{per_reading:.2f} over {readings} readings"))
    verdicts.append(("no lost process events", grew("procconn_gaps") == 0, f"{grew('procconn_gaps')} lost"))
if mode == "stress":
    # The storm's own processes, as the kernel announced them. Everything
    # else that ran meanwhile is among them too, which can only make the
    # counts larger and the cost per event an overestimate.
    forks = announced.get("fork", 0)
    execs = announced.get("exec", 0)
    exits = announced.get("exit", 0)
    announced_total = forks + execs + exits
    per_event_us = grew("process_cpu_time_us") / announced_total if announced_total else float("inf")
    started = int(os.environ["STORM_STARTED"])
    # A starter is a timeout and the shell it runs: those count against
    # the cap, like every process the storm starts.
    expected = int(os.environ["STORM_CAP"]) - 2 * int(os.environ["STORM_WORKERS"])
    told = forks >= started and exits >= started and (storm_kind == "fork" or execs >= started)
    verdicts.append(("the storm ran to its cap", started == expected, f"{started} of {expected} processes started"))
    verdicts.append(("the daemon was told of every process of the storm", started > 0 and told, f"for {started} processes: {forks} forks, {execs} execs, {exits} exits announced"))
    verdicts.append(("at most 100 µs of CPU time per process event announced", announced_total > 0 and per_event_us <= 100, f"{per_event_us:.0f} µs over {announced_total} events"))
    verdicts.append(("no lost process events", grew("procconn_gaps") == 0, f"{grew('procconn_gaps')} lost"))

out_path = os.environ.get("OVERHEAD_JSON_OUT", "")
if out_path:
    numbers = {key: after[key] - before[key] for key in after if isinstance(after[key], int) and isinstance(before.get(key), int)}
    record = {
        "mode": mode,
        "storm_kind": storm_kind if mode == "stress" else None,
        "seconds": elapsed,
        "before": before,
        "after": after,
        "delta": numbers,
        "events_by_source": by_source,
        "events_by_kind": by_kind,
        "announced": announced,
        "verdicts": [{"name": name, "passed": passed, "detail": detail} for name, passed, detail in verdicts],
    }
    with open(out_path, "w") as out:
        json.dump(record, out, indent=2, sort_keys=True)
        out.write("\n")

failed = 0
for name, detail in measured:
    print(f"  {name}: {detail}")
for name, passed, detail in verdicts:
    print(("PASS: " if passed else "FAIL: ") + f"{name} ({detail})")
    failed += not passed
if verdicts:
    print(f"overhead: {len(verdicts) - failed} passed, {failed} failed")
else:
    print("overhead: measured, judged by nobody")
sys.exit(1 if failed else 0)
REPORT

# The workload leaves nothing behind: the only widentd allowed afterwards
# is the one whose figures these are.
stray=0
for found in $(pgrep -x widentd); do
    [ "$found" = "$pid" ] || { echo "overhead: widentd $found is not the daemon measured ($pid): the workload left a daemon behind" >&2; stray=1; }
done
[ "$storm_status" -le "$report_status" ] || report_status="$storm_status"
[ "$stray" -le "$report_status" ] || report_status="$stray"
exit "$report_status"
