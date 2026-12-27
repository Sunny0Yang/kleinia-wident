#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# e2e-replay.sh — end-to-end test of the replay mode on a private bus.
#
# The daemon replays a recorded trace and serves what it concludes on a
# bus of its own. Nothing of the system is touched: a replay reads no
# cgroup and registers no trigger.
#
# A private bus is taken from the first of these that works:
#   1. dbus-broker-launch         socket-activated, on a socket of ours
#   2. python3 Gio.TestDBus       a session bus GLib starts
# If neither is there the script prints SKIPPED and exits 0.
#
# The trace is tests/traces/s2-build: a build in a login session, labelled.
# The signals are counted by what busctl monitor sees on the bus. gdbus
# monitor is not used for that: told a well-known name, it drops what the
# owner of the name sends before it has resolved the name, which is most
# of what a replay publishes.
# The tool is $WIDENT, else the one `just build` put into ./build-out/.
#
# Usage: tests/e2e-replay.sh

set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WIDENT="${WIDENT:-$ROOT/build-out/wident}"
TRACE="$ROOT/tests/traces/s2-build.jsonl"
LABELS="$ROOT/tests/traces/s2-build.labels.json"
INVALID="$ROOT/tests/fixtures/rules/invalid/unknown-axis-value.json"

WORK="$(mktemp -d /tmp/wident-e2e-XXXXXX)"
BUS_PID=""
DAEMON_PID=""
MONITOR_PID=""
ADDR=""
PASS=0
FAIL=0

cleanup()
{
    [ -n "$DAEMON_PID" ] && kill "$DAEMON_PID" 2>/dev/null
    [ -n "$DAEMON_PID" ] && wait "$DAEMON_PID" 2>/dev/null
    [ -n "$MONITOR_PID" ] && kill "$MONITOR_PID" 2>/dev/null
    [ -n "$BUS_PID" ] && kill -TERM "$BUS_PID" 2>/dev/null
    [ -n "$BUS_PID" ] && wait "$BUS_PID" 2>/dev/null
    rm -rf "$WORK"
}
trap cleanup EXIT

ok()   { echo "ok:   $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL: $*"; FAIL=$((FAIL + 1)); }

# check <desc> <cmd...> — the command must succeed.
check()
{
    local desc="$1"; shift
    if "$@" >"$WORK/out" 2>&1; then
        ok "$desc"
    else
        fail "$desc: $(head -n 2 "$WORK/out" | tr '\n' ' ')"
    fi
}

# check_py <desc> <program> — the program is python3 and reads nothing; it
# exits 0 when all is as it should be, and says what is not otherwise.
check_py()
{
    local desc="$1" program="$2"
    if python3 -I -c "$program" >"$WORK/out" 2>&1; then
        ok "$desc"
    else
        fail "$desc: $(head -n 3 "$WORK/out" | tr '\n' ' ')"
    fi
}

# ---------------- the private bus ----------------

# Whether the bus at $ADDR answers a call.
bus_answers()
{
    [ -n "$ADDR" ] &&
        busctl --address="$ADDR" call org.freedesktop.DBus /org/freedesktop/DBus \
            org.freedesktop.DBus ListNames >/dev/null 2>&1
}

# A socket-activated dbus-broker. The listening socket has to be file
# descriptor 3 of the launcher and LISTEN_PID its own pid, so python3 makes
# the socket and becomes the launcher without changing pid.
start_broker()
{
    export GIO_USE_VFS=local
    python3 - "$WORK/bus" >"$WORK/broker.log" 2>&1 <<'LISTENER' &
import os, socket, sys

listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(sys.argv[1])
listener.listen(64)
if listener.fileno() != 3:
    os.dup2(listener.fileno(), 3)
os.set_inheritable(3, True)
environment = dict(os.environ, LISTEN_FDS="1", LISTEN_PID=str(os.getpid()))
os.execvpe("dbus-broker-launch", ["dbus-broker-launch", "--scope", "user"], environment)
LISTENER
    BUS_PID=$!
    ADDR="unix:path=$WORK/bus"
}

# A session bus that GLib starts: its address is written to a file, and it
# stays up until it is ended.
start_testdbus()
{
    python3 - "$WORK/testdbus.address" >"$WORK/testdbus.log" 2>&1 <<'STARTER' &
import sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib
bus = Gio.TestDBus()
bus.up()
with open(sys.argv[1], "w") as address:
    address.write(bus.get_bus_address())
GLib.MainLoop().run()
STARTER
    BUS_PID=$!
    for _ in $(seq 1 50); do
        ADDR="$(cat "$WORK/testdbus.address" 2>/dev/null || true)"
        [ -n "$ADDR" ] && break
        sleep 0.1
    done
}

select_bus()
{
    if command -v dbus-broker-launch >/dev/null 2>&1 && command -v python3 >/dev/null 2>&1; then
        start_broker
    elif python3 -c 'import gi; gi.require_version("Gio", "2.0")' >/dev/null 2>&1 &&
         { command -v dbus-daemon >/dev/null 2>&1 || [ -x /usr/libexec/dbus-daemon ]; }; then
        start_testdbus
    else
        echo "e2e-replay: SKIPPED — no private session bus available (dbus-broker-launch, or python3 Gio.TestDBus with dbus-daemon)"
        exit 0
    fi
    for _ in $(seq 1 80); do
        bus_answers && return 0
        kill -0 "$BUS_PID" 2>/dev/null || break
        sleep 0.1
    done
    echo "e2e-replay: the private bus did not come up:"
    cat "$WORK/broker.log" "$WORK/testdbus.log" 2>/dev/null
    exit 1
}

# ---------------- the daemon ----------------

# wait_named — the daemon took its name and answers.
wait_named()
{
    local i
    for i in $(seq 1 100); do
        if "$WIDENT" show --bus-address="$ADDR" >/dev/null 2>&1; then
            return 0
        fi
        kill -0 "$DAEMON_PID" 2>/dev/null || return 1
        sleep 0.05
    done
    return 1
}

# start_replay <trace> — serves a replay of the trace, with a monitor on
# the bus that sees every signal from the moment before it starts.
start_replay()
{
    # No daemon of a replay before may still be on the bus: it would answer
    # in the place of the one started here.
    if busctl --address="$ADDR" --no-pager list 2>/dev/null | grep -qwx 'io.kleinia.Wident'; then
        fail "the name io.kleinia.Wident is taken before the replay starts: a daemon of an earlier replay is still running"
        return 1
    fi
    rm -f "$WORK/monitor.log"
    busctl --address="$ADDR" monitor io.kleinia.Wident >"$WORK/monitor.log" 2>&1 &
    MONITOR_PID=$!
    # The monitor has to be on the bus before the daemon says anything.
    sleep 0.3
    "$WIDENT" replay "$1" --serve="$ADDR" --rules-dir "$WORK/rules" >"$WORK/daemon.log" 2>&1 &
    DAEMON_PID=$!
    if ! wait_named; then
        fail "the daemon took its name on the bus"
        echo "---- daemon log ----"
        cat "$WORK/daemon.log"
        return 1
    fi
    ok "the daemon took its name on the bus"
}

# stop_replay — ends the daemon by SIGTERM and wants it to exit by itself.
stop_replay()
{
    [ -n "$DAEMON_PID" ] || return 0
    local status=0
    if kill -TERM "$DAEMON_PID" 2>/dev/null; then
        wait "$DAEMON_PID" 2>/dev/null || status=$?
    fi
    DAEMON_PID=""
    [ -n "$MONITOR_PID" ] && kill "$MONITOR_PID" 2>/dev/null
    wait "$MONITOR_PID" 2>/dev/null
    MONITOR_PID=""
    [ "$status" -eq 0 ]
}

# ---------------- the checks ----------------

run_checks()
{
    # The rule packs of the repository, and one that must be refused.
    mkdir -p "$WORK/rules"
    cp "$ROOT"/rules.d/*.json "$WORK/rules/"
    cp "$INVALID" "$WORK/rules/zz-invalid.json"

    # --- 1. the whole trace, served ---------------------------------
    start_replay "$TRACE" || return 1

    check_py "the subjects are the ones the trace has at its end" "
import json, subprocess, sys
shown = json.loads(subprocess.run(['$WIDENT', 'show', '--json', '--bus-address', '$ADDR'], capture_output=True, text=True, check=True).stdout)
units = sorted(entry['unit'] for entry in shown)
appeared, removed = set(), set()
with open('$TRACE') as trace:
    for line in trace:
        event = json.loads(line)['e']
        if event['kind'] == 'unit_appeared':
            appeared.add(event['manager'] + '/' + event['unit'])
        elif event['kind'] == 'unit_removed':
            removed.add(event['manager'] + '/' + event['unit'])
expected = sorted(appeared - removed)
sys.exit(f'ListSubjects gives {units}, the trace {expected}' if units != expected else 0)
"

    check_py "a pack that must be refused is refused, and said so" "
import json, subprocess, sys
stats = json.loads(subprocess.run(['$WIDENT', 'stats', '--json', '--bus-address', '$ADDR'], capture_output=True, text=True, check=True).stdout)
rejected = stats['rejected_rulepacks']
sys.exit(f'the refused packs are {rejected}' if not any('invalid.unknown-axis-value' in text for text in rejected) else 0)
"

    check_py "Resolve gives a Steam game its profile from its id alone" "
import json, subprocess, sys
profile = json.loads(subprocess.run(['$WIDENT', 'resolve', '--bus-address', '$ADDR', 'steam_appid=730'], capture_output=True, text=True, check=True).stdout)
wrong = []
if profile['scenario'] != 'game':
    wrong.append('the scenario is ' + str(profile['scenario']))
if profile['axes']['cpu']['value'] != 'interactive':
    wrong.append('cpu is ' + str(profile['axes']['cpu']['value']))
sys.exit('; '.join(wrong) if wrong else 0)
"
    stop_replay || fail "the replay of the whole trace ended cleanly on SIGTERM"

    # --- 2. every labelled interval, at its middle -------------------
    # A replay of the trace cut at that moment ends there: what it serves
    # is what was published at the middle of the interval.
    check_py "the trace is cut at the middle of every labelled interval" "
import json, sys
with open('$TRACE') as lines:
    records = lines.readlines()
first = json.loads(records[0])['t']
labels = json.load(open('$LABELS'))
wrong = []
for index, label in enumerate(labels['labels']):
    middle = first + (label['from_ms'] + label['to_ms']) * 500
    cut = sum(1 for line in records if json.loads(line)['t'] <= middle)
    with open(f'$WORK/cut{index}.jsonl', 'w') as out:
        out.writelines(records[:cut])
    with open(f'$WORK/label{index}.json', 'w') as out:
        json.dump(label, out)
    labels['trace'] = f'cut{index}.jsonl'
    with open(f'$WORK/cut{index}.labels.json', 'w') as out:
        json.dump(labels, out)
    if not 0 < cut < len(records):
        wrong.append(f'interval {index} falls on record {cut} of {len(records)}')
sys.exit('; '.join(wrong) if wrong else 0)
"
    intervals="$(python3 -I -c "import json; print(len(json.load(open('$LABELS'))['labels']))")"
    interval=0
    while [ "$interval" -lt "$intervals" ]; do
        start_replay "$WORK/cut$interval.jsonl" || return 1

        check_py "the profile at the middle of labelled interval $interval says what the label says" "
import json, subprocess, sys
label = json.load(open('$WORK/label$interval.json'))
profile = json.loads(subprocess.run(['$WIDENT', 'show', '--json', '--bus-address', '$ADDR', label['unit']], capture_output=True, text=True, check=True).stdout)
wrong = []
for lane in ('cpu', 'io', 'mem'):
    if lane in label and profile['axes'][lane]['value'] != label[lane]:
        wrong.append(lane + ' is ' + str(profile['axes'][lane]['value']) + ', not ' + label[lane])
if 'scenario' in label and profile['scenario'] != label['scenario']:
    wrong.append('scenario is ' + str(profile['scenario']) + ', not ' + label['scenario'])
if label.get('identity', {}).get('launch') and profile['identity']['launch'] != label['identity']['launch']:
    wrong.append('launch is ' + str(profile['identity']['launch']))
if 'attention' in label and profile['attention']['state'] != label['attention']:
    wrong.append('attention is ' + str(profile['attention']['state']))
sys.exit('; '.join(wrong) if wrong else 0)
"

        # --- 3. no event: nothing fires -------------------------------
        check_py "no timer fires once the replay of interval $interval is over" "
import json, subprocess, time, sys
def fired():
    stats = json.loads(subprocess.run(['$WIDENT', 'stats', '--json', '--bus-address', '$ADDR'], capture_output=True, text=True, check=True).stdout)
    return stats['timers_fired']
before = fired()
time.sleep(1.0)
after = fired()
sys.exit(f'timers_fired went from {before} to {after}' if before != after else 0)
"

        # --- 4. the signals ------------------------------------------
        # The monitor saw this replay whole; what it counted is compared
        # with what the core publishes in a replay of the same records.
        check_py "ProfileChanged is emitted once per published change in the replay of interval $interval" "
import json, subprocess, sys
with open('$WORK/monitor.log') as seen:
    count = sum(1 for line in seen if 'Member=ProfileChanged' in line)
# The figures of the cut trace are not judged here, only the count of publications is; the exit code that judges them is not looked at.
replayed = subprocess.run(['$WIDENT', 'replay', '$WORK/cut$interval.jsonl', '--rules-dir', '$WORK/rules', '--metrics', '--labels', '$WORK/cut$interval.labels.json', '--json'], capture_output=True, text=True)
metrics = json.loads(replayed.stdout)
if count != metrics['publications']:
    sys.exit(f'{count} signals against {metrics[\"publications\"]} publications')
"
        stop_replay || fail "the replay of interval $interval ended cleanly on SIGTERM"
        interval=$((interval + 1))
    done

    # --- 6. the image builds the runnable stage last ------------------
    # podman builds the stages in the order of the file and tags the last
    # one, so the runnable runtime stage has to come after the artifacts
    # stage that only carries the RPM.
    check "the last stage of dist/Containerfile is runtime" awk '
        toupper($0) ~ /^[[:space:]]*FROM/ {
            name = ""
            for (i = 1; i < NF; i++) if (toupper($i) == "AS") name = $(i + 1)
        }
        END {
            if (name != "runtime") {
                printf "the last FROM stage is named %s\n", (name == "" ? "nothing" : name) > "/dev/stderr"
                exit 1
            }
        }
    ' "$ROOT/dist/Containerfile"

    check_py "no process of the daemon is left" "
import os, subprocess, sys
found = subprocess.run(['pgrep', '-f', 'wident replay .*$ADDR'], capture_output=True, text=True).stdout.split()
left = [pid for pid in found if int(pid) != os.getpid() and int(pid) != os.getppid()]
sys.exit(f'left: {left}' if left else 0)
"
}

# ---------------- main ----------------

if [ ! -x "$WIDENT" ]; then
    echo "e2e-replay: $WIDENT is not there; build it first (just build)"
    exit 1
fi
if ! command -v busctl >/dev/null 2>&1; then
    echo "e2e-replay: SKIPPED — no busctl to watch the bus with"
    exit 0
fi
select_bus
echo "e2e-replay: bus = $ADDR"
run_checks
echo
echo "e2e-replay: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
