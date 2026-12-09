#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# overhead.sh — what the daemon costs, from its own figures and from what
# the kernel says about it.
#
#   tests/vm/overhead.sh idle            ten minutes of an idle system
#   tests/vm/overhead.sh interactive     fifteen minutes of the scenarios
#   tests/vm/overhead.sh stress          five minutes of a storm of processes
#   tests/vm/overhead.sh <seconds>       the same figures, judged by nobody
#
# It reads the daemon's figures over the system bus at the start and at the
# end, and crosses them with the kernel's: the third field of
# /proc/<pid>/schedstat says how often the daemon ran on a CPU, the
# voluntary context switches count its wake-ups, VmRSS is what it keeps in
# memory.
#
# The workload is part of the mode. Nothing runs while the system is idle,
# and nothing else should: the machine is left alone. The scenarios
# (scenarios.sh) run round after round while interactive measures, as many
# rounds as fit; the storm (storm.sh) runs in a scope of its own while
# stress measures. A mode whose workload did not happen fails.
#
# The pass lines are the first values:
#   idle          no timer fires; CPU time grows by at most 1.8 s; RSS at
#                 most 12 MB
#   interactive   the scenarios ran (at least 300 process events); at most
#                 0.3 % of one CPU on average; at most 6 file reads per
#                 reading of a cgroup; no process events lost
#   stress        the storm blew (at least 500 process events a second); at
#                 most 5 % of one CPU on average; no process events lost
#
# The scenarios are SCENARIOS, else S1 S2 S3 S4 S5 S6 S9; the storm has
# STORM_WORKERS process starters, 2 unless said.

set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
WIDENT="${WIDENT:-wident}"
SERVICE="${SERVICE:-kleinia-widentd.service}"
SCENARIOS="${SCENARIOS:-S1 S2 S3 S4 S5 S6 S9}"
STORM_WORKERS="${STORM_WORKERS:-2}"
# What one round of the scenarios takes at the most, with room to spare.
ROUND=330

case "${1:-}" in
    idle) MODE=idle; WAIT=600 ;;
    interactive) MODE=interactive; WAIT=900 ;;
    stress) MODE=stress; WAIT=300 ;;
    ''|*[!0-9]*) echo "usage: tests/vm/overhead.sh idle | interactive | stress | <seconds>" >&2; exit 2 ;;
    *) MODE=report; WAIT="$1" ;;
esac

pid="$(systemctl show -p MainPID --value "$SERVICE")"
[ -n "$pid" ] && [ "$pid" != 0 ] || { echo "overhead: $SERVICE is not running" >&2; exit 2; }

WORKLOAD_PID=""
cleanup()
{
    [ -n "$WORKLOAD_PID" ] && kill "$WORKLOAD_PID" >/dev/null 2>&1
    [ "$MODE" = stress ] && systemctl --user stop wident-storm.scope >/dev/null 2>&1
}
trap cleanup EXIT

# interactive_workload — the scenarios in the background, one round after
# the other, as long as a whole round still fits into the measurement.
interactive_workload()
{
    local until=$((SECONDS + WAIT - ROUND))
    (
        while [ "$SECONDS" -lt "$until" ]; do
            bash "$HERE/scenarios.sh" $SCENARIOS
        done
    ) &
    WORKLOAD_PID=$!
}

# stress_workload — the storm in a scope of its own, for the whole time.
stress_workload()
{
    systemd-run --user --scope --quiet --unit=wident-storm bash "$HERE/storm.sh" "$WAIT" "$STORM_WORKERS" &
    WORKLOAD_PID=$!
}

case "$MODE" in
    interactive) interactive_workload ;;
    stress) stress_workload ;;
esac

# figures — the daemon's figures and the kernel's, as one JSON line.
figures()
{
    SCHEDSTAT="$(awk '{print $3}' "/proc/$pid/schedstat")" \
    SWITCHES="$(awk '/^voluntary_ctxt_switches/ {print $2}' "/proc/$pid/status")" \
    RSS="$(awk '/VmRSS/ {print $2}' "/proc/$pid/status")" \
    python3 -I - "$("$WIDENT" stats --json)" <<'FIGURES'
import json, os, sys

stats = json.loads(sys.argv[1])
stats["schedstat_runs"] = int(os.environ["SCHEDSTAT"])
stats["wakeups_kernel"] = int(os.environ["SWITCHES"])
stats["rss_kib"] = int(os.environ["RSS"])
print(json.dumps(stats, sort_keys=True))
FIGURES
}

started="$SECONDS"
before="$(figures)"
sleep "$WAIT"
after="$(figures)"
elapsed=$((SECONDS - started))

BEFORE="$before" AFTER="$after" ELAPSED="$elapsed" MODE="$MODE" python3 -I <<'REPORT'
import json
import os
import sys

before = json.loads(os.environ["BEFORE"])
after = json.loads(os.environ["AFTER"])
elapsed = float(os.environ["ELAPSED"])
mode = os.environ["MODE"]


def grew(key):
    return after[key] - before[key]


def share(key):
    return grew(key) / (elapsed * 1e6)


def process_events():
    return after["events_by_source"].get("procconn", 0) - before["events_by_source"].get("procconn", 0)


per_source = ", ".join(
    f"{source} {after['events_by_source'].get(source, 0) - before['events_by_source'].get(source, 0)}"
    for source in sorted(after["events_by_source"])
)
readings = grew("samples")
per_reading = grew("sample_file_reads") / readings if readings else 0.0
measured = [
    ("seconds measured", f"{elapsed:.0f}"),
    ("CPU time", f"{grew('process_cpu_time_us') / 1e6:.3f} s, {100 * share('process_cpu_time_us'):.3f} % of one CPU"),
    ("runs on a CPU", f"{grew('schedstat_runs')} by the kernel's count ({before['schedstat_runs']} to {after['schedstat_runs']})"),
    ("wake-ups", f"{grew('voluntary_ctxt_switches')} by the daemon's count, {grew('wakeups_kernel')} by the kernel's"),
    ("timers fired", f"{grew('timers_fired')}"),
    ("file reads", f"{grew('file_reads')}, {grew('file_read_bytes')} bytes"),
    ("readings of cgroups", f"{readings}, {per_reading:.2f} files each"),
    ("events", f"{grew('events_total')}, {grew('events_total') / elapsed:.1f} a second: {per_source}; lost process events {grew('procconn_gaps')}"),
    ("D-Bus signals", f"{grew('signals_emitted')}"),
    ("RSS", f"{after['rss_kib'] / 1024:.1f} MB, was {before['rss_kib'] / 1024:.1f} MB"),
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
    per_second = process_events() / elapsed
    verdicts.append(("the storm blew: at least 500 process events a second", per_second >= 500, f"{per_second:.0f} process events a second"))
    verdicts.append(("at most 5 % of one CPU", share("process_cpu_time_us") <= 0.05, f"{100 * share('process_cpu_time_us'):.3f} %"))
    verdicts.append(("no lost process events", grew("procconn_gaps") == 0, f"{grew('procconn_gaps')} lost"))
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
