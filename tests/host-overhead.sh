#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# host-overhead.sh — what the daemon costs on the machine the build was
# made on, measured by tests/vm/overhead.sh against a daemon of this build.
#
#   tests/host-overhead.sh [idle | interactive | stress]...
#
# With no mode the three storms run: fork, exec-same and exec-distinct.
# Each mode is one measurement as tests/vm/overhead.sh makes it in the
# image; the modes run one after the other, against the same daemon.
#
# The daemon is this build's (./build-out/widentd), run as the user and
# fenced as the unit of the image fences it and further: a service of the
# user's manager with at most 256 MiB of memory, no swap, and an end by
# time. It serves on a bus of the test's own and observes the system as the
# installed daemon does, within what the user may read: the environment and
# the executable of other users' processes are not among that, and the
# daemon says so. The tool and the scenarios reach it through
# DBUS_SYSTEM_BUS_ADDRESS, which is where `wident` without --bus-address
# looks for the system bus.
#
# The scenarios of interactive are SCENARIOS, else S1 S3 S4 S5 S6 S9: S2
# builds in a container image that would be pulled into the user's store.
# Nothing is measured in the first WARMUP seconds after the daemon is up
# (20 unless said): the subjects it found at its start are read on a ramp
# until then, and each gets a first profile.
#
# With OVERHEAD_OUT_DIR named, everything that was measured is written
# there, one JSON file per measurement (tests/vm/overhead.sh says what a
# file holds).
#
# Nothing is installed. The daemon is stopped, the bus ended and the work
# directory gone when the script ends, by its end or by a signal; a daemon
# that logged an error, did not end on SIGTERM, or is left behind fails.

set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WIDENTD="$ROOT/build-out/widentd"
WIDENT="$ROOT/build-out/wident"
UNIT="wident-host-overhead"
SCENARIOS="${SCENARIOS:-S1 S3 S4 S5 S6 S9}"
KINDS="fork exec-same exec-distinct"
# How long the daemon is given after it is up before anything is measured.
WARMUP="${WARMUP:-20}"

[ -x "$WIDENTD" ] && [ -x "$WIDENT" ] || { echo "host-overhead: ./build-out/widentd and ./build-out/wident are not there: build first" >&2; exit 2; }
for found in $(pgrep -x widentd); do
    echo "host-overhead: widentd $found is running already; the figures would not be this build's" >&2
    exit 2
done

MODES=("$@")
[ ${#MODES[@]} -gt 0 ] || MODES=(stress)

# How long the daemon may run at the most: the modes' times, the start's
# settling, and room for the storms and for the rounds of the scenarios.
limit=$((WARMUP + 120))
for mode in "${MODES[@]}"; do
    case "$mode" in
        idle) limit=$((limit + 660)) ;;
        interactive) limit=$((limit + 1290)) ;;
        stress) limit=$((limit + 3 * 240)) ;;
        *) echo "host-overhead: '$mode' is not a mode: idle, interactive or stress" >&2; exit 2 ;;
    esac
done

WORK="$(mktemp -d /tmp/wident-host-XXXXXX)"
BUS_PID=""
status=0

cleanup()
{
    command systemctl --user stop "$UNIT.service" >/dev/null 2>&1
    [ -n "$BUS_PID" ] && kill -TERM "$BUS_PID" 2>/dev/null
    [ -n "$BUS_PID" ] && wait "$BUS_PID" 2>/dev/null
    rm -rf "$WORK"
}
trap cleanup EXIT

source "$ROOT/tests/lib/private-bus.sh"
private_bus_start "$WORK"
case $? in
    0) ;;
    1)
        echo "host-overhead: no private session bus to serve the daemon on (dbus-broker-launch, or python3 Gio.TestDBus with dbus-daemon)" >&2
        exit 2
        ;;
    *)
        echo "host-overhead: the private bus did not come up:" >&2
        cat "$WORK/broker.log" "$WORK/testdbus.log" 2>/dev/null >&2
        exit 1
        ;;
esac

# A unit of an earlier run that did not get as far as stopping the daemon
# would keep the name.
command systemctl --user stop "$UNIT.service" >/dev/null 2>&1
systemd-run --user --quiet --unit="$UNIT" \
    -p MemoryMax=256M -p MemorySwapMax=0 -p "RuntimeMaxSec=$limit" \
    "$WIDENTD" --bus-address="$ADDR" --rules-dir "$ROOT/rules.d" ||
    { echo "host-overhead: the daemon cannot be started" >&2; exit 1; }

# The daemon is up once it took its name and answers.
up=1
for _ in $(seq 1 100); do
    if "$WIDENT" show --bus-address="$ADDR" >/dev/null 2>&1; then
        up=0
        break
    fi
    command systemctl --user is-active --quiet "$UNIT.service" || break
    sleep 0.1
done
if [ "$up" -ne 0 ]; then
    echo "host-overhead: the daemon did not take its name on the bus:" >&2
    command journalctl --user -u "$UNIT.service" --no-pager -o cat -n 20 >&2
    exit 1
fi
daemon_pid="$(command systemctl --user show -p MainPID --value "$UNIT.service")"
echo "host-overhead: the daemon is $daemon_pid, in $UNIT.service, on $ADDR"

# What the daemon found at its start is read on a ramp — every hundred
# milliseconds, then twice that, for a few seconds — and each subject it
# found gets a first profile. None of that is the cost of a workload, so
# the measurements begin once the ramp is over.
echo "host-overhead: $WARMUP seconds for the start to settle"
sleep "$WARMUP"

for mode in "${MODES[@]}"; do
    # The whole of what was measured goes to OVERHEAD_OUT_DIR when it is
    # named: one file per measurement.
    record=""
    if [ -n "${OVERHEAD_OUT_DIR:-}" ]; then
        mkdir -p "$OVERHEAD_OUT_DIR"
        record="$OVERHEAD_OUT_DIR/$mode.json"
    fi
    case "$mode" in
        stress)
            for kind in $KINDS; do
                echo "host-overhead: overhead.sh stress $kind"
                [ -n "$record" ] && record="$OVERHEAD_OUT_DIR/stress-$kind.json"
                (
                    export SERVICE="$UNIT.service" SYSTEMCTL="systemctl --user" WIDENT="$WIDENT" WIDENT_BUS_ADDRESS="$ADDR"
                    export DBUS_SYSTEM_BUS_ADDRESS="$ADDR" SCENARIOS OVERHEAD_JSON_OUT="$record"
                    bash "$ROOT/tests/vm/overhead.sh" stress "$kind"
                ) || status=1
            done
            ;;
        *)
            echo "host-overhead: overhead.sh $mode"
            (
                export SERVICE="$UNIT.service" SYSTEMCTL="systemctl --user" WIDENT="$WIDENT" WIDENT_BUS_ADDRESS="$ADDR"
                export DBUS_SYSTEM_BUS_ADDRESS="$ADDR" SCENARIOS OVERHEAD_JSON_OUT="$record"
                bash "$ROOT/tests/vm/overhead.sh" "$mode"
            ) || status=1
            ;;
    esac
done

# The daemon ends on SIGTERM, as the service's stop makes it, and by
# itself: that is the clean end of a daemon.
kill -TERM "$daemon_pid" 2>/dev/null
for _ in $(seq 1 100); do
    kill -0 "$daemon_pid" 2>/dev/null || break
    sleep 0.1
done
if kill -0 "$daemon_pid" 2>/dev/null; then
    echo "host-overhead: the daemon $daemon_pid did not end on SIGTERM within ten seconds" >&2
    status=1
fi

# What the daemon said: an error fails, the warnings are shown once.
command journalctl --user -u "$UNIT.service" --no-pager -o cat >"$WORK/daemon.log" 2>/dev/null
if grep -q '^<3>' "$WORK/daemon.log"; then
    echo "host-overhead: the daemon logged an error:" >&2
    grep '^<3>' "$WORK/daemon.log" >&2
    status=1
fi
echo "host-overhead: the daemon's warnings, each once:"
warnings="$(grep '^<4>' "$WORK/daemon.log" | sort -u)"
if [ -n "$warnings" ]; then
    echo "$warnings" | sed 's/^/  /'
else
    echo "  none"
fi

for found in $(pgrep -x widentd); do
    echo "host-overhead: widentd $found is left behind" >&2
    status=1
done

echo "host-overhead: $([ "$status" -eq 0 ] && echo passed || echo FAILED)"
exit "$status"
