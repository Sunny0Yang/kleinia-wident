#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# scenarios.sh — the end-to-end scenarios of a kleinia image, run inside
# the image against the installed daemon.
#
# It runs as the logged-in user, in the desktop session's environment:
#
#   XDG_RUNTIME_DIR=/run/user/$(id -u) WAYLAND_DISPLAY=wayland-0 \
#   DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus \
#   tests/vm/scenarios.sh [S1 S3 ...]
#
# Each scenario starts a workload in a scope of its own (or an application
# the desktop starts), reads what the daemon publishes about it over the
# system bus, and says PASS, FAIL or SKIP. Whatever comes out, the workload
# is stopped at the end.
#
# What the image lacks decides a few workloads. There is no fio: S3 and S4
# read a large file with plain reads that bypass the page cache, so that
# the reads reach the storage. There is no compiler and no make: S2 builds
# in a container.

set -u

WIDENT="${WIDENT:-wident}"
ME="user-$(id -u)"

PASS=0
FAIL=0
SKIPPED=0
SCOPES=()
CHILDREN=()

ok()   { echo "PASS: $*"; PASS=$((PASS + 1)); }
bad()  { echo "FAIL: $*"; FAIL=$((FAIL + 1)); }
skip() { echo "SKIP: $*"; SKIPPED=$((SKIPPED + 1)); }

cleanup()
{
    for scope in "${SCOPES[@]:-}"; do
        [ -n "$scope" ] && systemctl --user stop "$scope.scope" >/dev/null 2>&1
    done
    for child in "${CHILDREN[@]:-}"; do
        [ -n "$child" ] && kill "$child" >/dev/null 2>&1
    done
    pkill -u "$(id -u)" -f wident-vm-workload >/dev/null 2>&1
}
trap cleanup EXIT

# profile <subject> — what the daemon publishes about the subject, as
# JSON; nothing when the subject is not tracked.
profile()
{
    "$WIDENT" show --json "$1" 2>/dev/null
}

# holds <subject> <expression over p> — whether the profile satisfies the
# expression. A missing or malformed profile satisfies nothing.
holds()
{
    printf '%s' "$(profile "$1")" | WIDENT_TEST="$2" python3 -I -c '
import json, os, sys
try:
    p = json.load(sys.stdin)
except ValueError:
    sys.exit(1)
sys.exit(0 if eval(os.environ["WIDENT_TEST"]) else 1)
'
}

# await <subject> <seconds> <expression over p> — whether the profile
# satisfies the expression within the time.
await()
{
    local subject="$1" seconds="$2" test="$3" deadline
    deadline=$((SECONDS + seconds))
    while [ "$SECONDS" -lt "$deadline" ]; do
        holds "$subject" "$test" && return 0
        sleep 0.2
    done
    holds "$subject" "$test"
}

# says <subject> — the cpu, io and scenario of the profile, for a failure.
says()
{
    printf '%s' "$(profile "$1")" | python3 -I -c '
import json, sys
try:
    p = json.load(sys.stdin)
except ValueError:
    print("no profile")
    sys.exit()
print("cpu", p["axes"]["cpu"]["value"], "io", p["axes"]["io"]["value"], "scenario", p["scenario"], "attention", p["attention"]["state"], "launch", p["identity"]["launch"])
'
}

# in_scope <name> <command...> — runs the command in a user scope named
# <name>.scope, in the background.
in_scope()
{
    local name="$1"; shift
    systemd-run --user --scope --quiet --unit="$name" "$@" &
    CHILDREN+=($!)
    SCOPES+=("$name")
}

# first_subject <prefix> <seconds> — the first subject whose identifier
# starts with `<ME>/<prefix>`, within the time; nothing otherwise.
first_subject()
{
    local prefix="$1" seconds="$2" deadline=$((SECONDS + $2)) found=""
    while [ "$SECONDS" -lt "$deadline" ]; do
        found="$("$WIDENT" show 2>/dev/null | awk -v p="$ME/$prefix" 'index($1, p) == 1 && $1 ~ /^[^ ]+$/ {print $1; exit}')"
        [ -n "$found" ] && break
        sleep 0.2
    done
    printf '%s' "$found"
}

# --------------------------------------------------------------- S1, S9
launch_firefox()
{
    flatpak run org.mozilla.firefox --new-window about:blank >/dev/null 2>&1 &
    CHILDREN+=($!)
    first_subject "app-flatpak-org.mozilla.firefox-" 10
}

close_firefox()
{
    pkill -u "$(id -u)" -f 'org.mozilla.firefox' >/dev/null 2>&1
}

# firefox_gone — waits until no Flatpak Firefox is a subject any more: a
# scope that is ending is still one for a moment.
firefox_gone()
{
    local deadline=$((SECONDS + 15))
    while [ "$SECONDS" -lt "$deadline" ]; do
        [ -z "$(first_subject "app-flatpak-org.mozilla.firefox-" 1)" ] && return 0
        sleep 0.2
    done
    return 1
}

s1()
{
    flatpak info org.mozilla.firefox >/dev/null 2>&1 || { skip "S1: Firefox is not installed as a Flatpak"; return; }
    [ -n "${WAYLAND_DISPLAY:-}" ] || { skip "S1: no desktop session to show a window in"; return; }
    local subject; subject="$(launch_firefox)"
    [ -n "$subject" ] || { close_firefox; bad "S1: no subject of the Flatpak Firefox appeared within 10 s"; return; }
    local started=$SECONDS
    if await "$subject" 5 "p['identity']['launch'] == 'flatpak' and p['identity']['desktop_id'] == 'org.mozilla.firefox' and p['axes']['cpu']['value'] is not None"; then
        ok "S1: the Flatpak Firefox is a subject with launch flatpak and desktop id org.mozilla.firefox, within $((SECONDS - started)) s; it says: $(says "$subject")"
    else
        bad "S1: what is published is not a Flatpak with that desktop id: $(says "$subject")"
    fi
    close_firefox
}

s9()
{
    flatpak info org.mozilla.firefox >/dev/null 2>&1 || { skip "S9: Firefox is not installed as a Flatpak"; return; }
    [ -n "${WAYLAND_DISPLAY:-}" ] || { skip "S9: no desktop session to show a window in"; return; }
    close_firefox
    firefox_gone || { bad "S9: an invocation of Firefox from before is still a subject"; return; }
    local first; first="$(launch_firefox)"
    [ -n "$first" ] || { close_firefox; bad "S9: the application did not start the first time"; return; }
    await "$first" 5 "p['axes']['cpu']['value'] is not None" || { close_firefox; bad "S9: nothing was published for the first invocation: $(says "$first")"; return; }
    local published; published="$(profile "$first")"
    close_firefox
    # The subject is gone once the daemon saw the scope end and whatever
    # it published before is no longer asked for.
    local deadline=$((SECONDS + 10))
    while [ "$SECONDS" -lt "$deadline" ] && [ -n "$(profile "$first")" ]; do
        sleep 0.2
    done
    local second; second="$(launch_firefox)"
    if [ -z "$(profile "$first")" ] && [ "$second" != "$first" ] && await "$second" 5 "p['axes']['cpu']['value'] is not None"; then
        ok "S9: the application started again is a new subject ($second), and the first ($first) is gone"
    else
        bad "S9: first still $([ -z "$(profile "$first")" ] && echo gone || echo there), second '$second': $(says "$second")"
    fi
    close_firefox
}

# --------------------------------------------------------------- S2
s2()
{
    command -v podman >/dev/null 2>&1 || { skip "S2: neither a compiler, make nor podman is installed"; return; }
    # A run before may have left its container and its scope behind; a unit
    # that is still loaded cannot be started again under the same name.
    systemctl --user stop wident-s2-build.scope >/dev/null 2>&1
    podman rm -f wident-s2-build >/dev/null 2>&1
    systemctl --user reset-failed wident-s2-build.scope >/dev/null 2>&1
    local scratch; scratch="$(mktemp -d /tmp/wident-s2-XXXXXX)"
    printf 'all:\n\tsh spin.sh\n' >"$scratch/Makefile"
    cat >"$scratch/spin.sh" <<'SPIN'
# Twenty seconds of work on one core, with what the base image has.
end=$((SECONDS + 20))
while [ "$SECONDS" -lt "$end" ]; do
    :
done
SPIN
    # The build tools come from the container image; the subject is the
    # scope podman puts the container in. Pulling the image the first time
    # and installing make take a while, in which the scope is already a
    # subject doing nothing.
    in_scope wident-s2-build podman run --rm --name wident-s2-build -v "$scratch":/src:Z -w /src registry.fedoraproject.org/fedora:44 \
        sh -c 'dnf -q -y install make >/dev/null 2>&1 && make'
    local subject; subject="$(first_subject "libpod-" 120)"
    [ -n "$subject" ] || { bad "S2: no scope of a container appeared within 120 s"; rm -rf "$scratch"; return; }
    if await "$subject" 150 "p['scenario'] == 'build' and p['axes']['cpu']['value'] == 'throughput'"; then
        ok "S2: make in the terminal's container is build work with cpu throughput: $(says "$subject")"
    else
        bad "S2: the container scope is not build work: $(says "$subject")"
    fi
    systemctl --user stop wident-s2-build.scope >/dev/null 2>&1
    podman rm -f wident-s2-build >/dev/null 2>&1
    systemctl --user reset-failed wident-s2-build.scope >/dev/null 2>&1
    rm -rf "$scratch"
}

# --------------------------------------------------------------- S3, S4
# A large file of the image to read.
big_file()
{
    find /usr /var/lib/flatpak -xdev -type f -size +80M 2>/dev/null | head -n 1
}

direct_reader()
{
    cat >/tmp/wident-vm-workload-"$1" <<'READER'
import mmap, os, random, sys, time

path, mode = sys.argv[1], sys.argv[2]
# Direct reads go around the page cache, so that every read reaches the
# storage; their buffers have to be aligned to pages, which anonymous
# mappings are.
fd = os.open(path, os.O_RDONLY | os.O_DIRECT)
size = os.fstat(fd).st_size
big = mmap.mmap(-1, 1 << 20)
small = mmap.mmap(-1, 4096)
rng = random.Random(7)
end = time.monotonic() + 40
while time.monotonic() < end:
    if mode == "sequential":
        os.lseek(fd, 0, os.SEEK_SET)
        while os.readv(fd, [big]):
            pass
    else:
        os.preadv(fd, [small], rng.randrange(0, max(size - 4096, 1)) // 4096 * 4096)
READER
}

s3()
{
    local file; file="$(big_file)"
    [ -n "$file" ] || { skip "S3: no large file to read"; return; }
    direct_reader s3
    in_scope wident-s3-stream python3 /tmp/wident-vm-workload-s3 "$file" sequential
    local subject="$ME/wident-s3-stream.scope"
    if await "$subject" 15 "p['axes']['io']['value'] == 'stream-read'"; then
        ok "S3: a sequential reader is io stream-read"
    else
        bad "S3: not io stream-read: $(says "$subject")"
    fi
    systemctl --user stop wident-s3-stream.scope >/dev/null 2>&1
}

s4()
{
    local file; file="$(big_file)"
    [ -n "$file" ] || { skip "S4: no large file to read"; return; }
    direct_reader s4
    in_scope wident-s4-random python3 /tmp/wident-vm-workload-s4 "$file" random
    local subject="$ME/wident-s4-random.scope"
    if await "$subject" 15 "p['axes']['io']['value'] in ('latency', 'unknown')"; then
        ok "S4: a 4 KiB random reader is io latency or unknown, and not a stream"
    else
        bad "S4: io must be latency or unknown: $(says "$subject")"
    fi
    systemctl --user stop wident-s4-random.scope >/dev/null 2>&1
}

# --------------------------------------------------------------- S5
s5()
{
    cat >/tmp/wident-vm-workload-s5 <<'SPIN'
import sys, time
end = time.monotonic() + float(sys.argv[1])
x = 1.0000001
while time.monotonic() < end:
    for _ in range(200000):
        x = x * 1.0000001 % 10.0
SPIN
    in_scope wident-s5-cpu bash -c 'for worker in 1 2 3 4 5 6 7 8; do python3 /tmp/wident-vm-workload-s5 30 & done; wait'
    local subject="$ME/wident-s5-cpu.scope"
    if await "$subject" 10 "p['axes']['cpu']['value'] == 'throughput' and p['scenario'] == 'batch-compute' and p['attention']['state'] != 'focused'"; then
        ok "S5: eight busy processes are cpu throughput, scenario batch-compute, and not focused"
    else
        bad "S5: $(says "$subject")"
    fi
    systemctl --user stop wident-s5-cpu.scope >/dev/null 2>&1
}

# --------------------------------------------------------------- S6
s6()
{
    command -v pw-cat >/dev/null 2>&1 || { skip "S6: pw-cat is not installed"; return; }
    local scratch; scratch="$(mktemp -d /tmp/wident-s6-XXXXXX)"
    python3 - "$scratch/tone.wav" <<'TONE'
import math, struct, sys, wave
rate = 48000
with wave.open(sys.argv[1], "wb") as tone:
    tone.setnchannels(1)
    tone.setsampwidth(2)
    tone.setframerate(rate)
    tone.writeframes(b"".join(struct.pack("<h", int(8000 * math.sin(2 * math.pi * 440 * index / rate))) for index in range(rate * 35)))
TONE
    cat >"$scratch/call.sh" <<CALL
pw-cat -p --volume 0 --media-role Communication "$scratch/tone.wav" &
playing=\$!
pw-cat -r --volume 0 -P '{ media.role=Communication stream.capture.sink=true }' "$scratch/recording.wav" &
recording=\$!
sleep 25
kill "\$recording" "\$playing"
wait "\$recording" "\$playing" 2>/dev/null || true
CALL
    in_scope wident-s6-call bash "$scratch/call.sh"
    local subject="$ME/wident-s6-call.scope"
    if await "$subject" 10 "p['scenario'] == 'video-call' and p['devices']['audio'] is not None and p['devices']['audio']['capturing']"; then
        ok "S6: a Communication stream that plays and one that records are a video call"
    else
        bad "S6: $(says "$subject")"
    fi
    systemctl --user stop wident-s6-call.scope >/dev/null 2>&1
    rm -rf "$scratch"
}

# --------------------------------------------------------------- S7
s7()
{
    flatpak info io.github.celluloid_player.Celluloid >/dev/null 2>&1 || { skip "S7: Celluloid is not installed"; return; }
    local engines
    engines="$(grep -ls '^drm-engine-' /proc/*/fdinfo/* 2>/dev/null | wc -l)"
    [ "$engines" -gt 0 ] || { skip "S7: no DRM descriptor of any process reports engine statistics on this machine, which the scenario needs"; return; }
    skip "S7: playing a video needs the desktop driven by hand"
}

# --------------------------------------------------------------- S8
s8()
{
    busctl --user call org.freedesktop.DBus NameHasOwner io.kleinia.Desktop >/dev/null 2>&1 ||
        { skip "S8: nothing on the session bus publishes the focus: the desktop extension running in this session is not the one that does"; return; }
    skip "S8: switching windows needs the desktop driven by hand"
}

# --------------------------------------------------------------- main
wanted=("$@")
[ "${#wanted[@]}" -eq 0 ] && wanted=(S1 S2 S3 S4 S5 S6 S7 S8 S9)
for scenario in "${wanted[@]}"; do
    echo "--- $scenario"
    if declare -F "s${scenario#[Ss]}" >/dev/null; then
        "s${scenario#[Ss]}"
    else
        skip "$scenario: no such scenario"
    fi
done
echo
echo "scenarios: $PASS passed, $FAIL failed, $SKIPPED skipped"
[ "$FAIL" -eq 0 ]
