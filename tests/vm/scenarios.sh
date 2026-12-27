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
# is stopped at the end. S7 launches the media player from the command
# line; S8 drives the daemon with a fake of the desktop extension that
# publishes the focus of the session.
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
FIFO=""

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
    # Whatever was recorded is gone; one that survived the first kill is
    # killed for good, and one that survives that is said.
    for child in "${CHILDREN[@]:-}"; do
        [ -n "$child" ] || continue
        kill -0 "$child" >/dev/null 2>&1 || continue
        sleep 0.5
        kill -9 "$child" >/dev/null 2>&1
        kill -0 "$child" >/dev/null 2>&1 && echo "cleanup: workload $child survived SIGKILL" >&2
    done
    exec 3>&- 2>/dev/null || true
    [ -n "$FIFO" ] && rm -f "$FIFO"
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
# <name>.scope, in the background. The scope is fenced so that a workload
# cannot run away: at most 256 MiB of memory and no swap for it, and it is
# ended ten minutes in at the latest, hard-killed two seconds after that.
in_scope()
{
    local name="$1"; shift
    systemd-run --user --scope -p MemoryMax=256M -p MemorySwapMax=0 --quiet --unit="$name" \
        timeout -k 2 600 "$@" &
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
    if ! await "$subject" 15 "p['axes']['io']['value'] == 'latency'"; then
        bad "S4: a 4 KiB random reader is not io latency: $(says "$subject")"
        systemctl --user stop wident-s4-random.scope >/dev/null 2>&1
        return
    fi
    # A reader of single pages is never a stream: what it says two seconds
    # later is what it says for good, and not a fall-back to unknown.
    sleep 2
    if holds "$subject" "p['axes']['io']['value'] != 'unknown'"; then
        ok "S4: a 4 KiB random reader is io latency, and not unknown two seconds later"
    else
        bad "S4: io was latency and is $(says "$subject") two seconds later"
    fi
    systemctl --user stop wident-s4-random.scope >/dev/null 2>&1
}

# --------------------------------------------------------------- S5
s5()
{
    if ! busctl --user call org.freedesktop.DBus NameHasOwner io.kleinia.Desktop >/dev/null 2>&1; then
        skip "S5: nothing on the session bus owns io.kleinia.Desktop, so no attention is ever published and the assertion that the subject is not focused cannot fail; the scenario needs the focus publisher of the desktop"
        return
    fi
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
# close_celluloid — ends the player and the invocation of Flatpak that
# carries it, whatever became of them.
close_celluloid()
{
    pkill -u "$(id -u)" -f '[Cc]elluloid' >/dev/null 2>&1
}

s7()
{
    flatpak info io.github.celluloid_player.Celluloid >/dev/null 2>&1 || { skip "S7: Celluloid is not installed"; return; }
    local video
    video="${WIDENT_TEST_VIDEO:-$(find /usr/share /usr/local/share -xdev -type f \( -iname '*.mp4' -o -iname '*.webm' -o -iname '*.mkv' -o -iname '*.avi' \) 2>/dev/null | head -n 1)}"
    [ -n "$video" ] || { skip "S7: no video file to play"; return; }
    local engines
    engines="$(grep -ls '^drm-engine-' /proc/*/fdinfo/* 2>/dev/null | wc -l)"
    [ "$engines" -gt 0 ] || { skip "S7: no DRM descriptor of any process reports engine statistics on this machine, which the scenario needs"; return; }
    close_celluloid
    timeout -k 2 120 flatpak run io.github.celluloid_player.Celluloid "$video" >/dev/null 2>&1 &
    local player=$!
    CHILDREN+=("$player")
    local subject; subject="$(first_subject "app-flatpak-io.github.celluloid_player.Celluloid-" 15)"
    if [ -z "$subject" ]; then
        close_celluloid
        bad "S7: no subject of Celluloid appeared within 15 s"
        return
    fi
    if await "$subject" 30 "p['scenario'] == 'video-playback'"; then
        ok "S7: Celluloid playing $video is scenario video-playback: $(says "$subject")"
    else
        bad "S7: a playing Celluloid is not video-playback: $(says "$subject")"
    fi
    close_celluloid
}

# --------------------------------------------------------------- S8
# The fake of the desktop extension that drives this scenario: it owns
# io.kleinia.Desktop on the session bus and emits io.kleinia.Focus1's
# FocusChanged and WindowsChanged, one change per JSON line on its
# standard input — {"focus": {"app_id": .., "pid": .., "title": ..,
# "fullscreen": ..}, "windows": [[pid, fullscreen], ..]}, "focus": null
# for no focused window at all. It exits at the end of its input.
fake_publisher()
{
    cat >/tmp/wident-vm-workload-s8-publisher.py <<'PUBLISHER'
import json, sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

NAME = "io.kleinia.Desktop"
PATH = "/io/kleinia/Desktop"
INTERFACE = "io.kleinia.Focus1"

connection = Gio.bus_get_sync(Gio.BusType.SESSION, None)
owned = connection.call_sync(
    "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
    "RequestName",
    # Flag 2 replaces whoever may own the name already.
    GLib.Variant("(su)", (NAME, 2)),
    GLib.VariantType("(u)"), Gio.DBusCallFlags.NONE, -1, None,
).unpack()[0]
print("NAME", owned, flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    change = json.loads(line)
    focus = change.get("focus")
    if focus is None:
        connection.emit_signal(None, PATH, INTERFACE, "FocusChanged",
                               GLib.Variant("(susbb)", ("", 0, "", False)))
    else:
        connection.emit_signal(None, PATH, INTERFACE, "FocusChanged",
                               GLib.Variant("(susbb)", (focus["app_id"], focus["pid"],
                                                        focus.get("title", ""), bool(focus.get("fullscreen", False)))))
    connection.emit_signal(None, PATH, INTERFACE, "WindowsChanged",
                           GLib.Variant("(a(ub))", ([tuple(window) for window in change.get("windows", [])],)))
    print("EMITTED", flush=True)
PUBLISHER
}

s8()
{
    python3 -c 'import gi' >/dev/null 2>&1 || { skip "S8: the fake publisher needs python3-gobject"; return; }
    fake_publisher
    # A subject of its own to look at.
    systemctl --user stop wident-s8-idle.scope >/dev/null 2>&1
    in_scope wident-s8-idle sleep 120
    local subject="$ME/wident-s8-idle.scope"
    await "$subject" 10 "p is not None" || { bad "S8: the idle scope did not become a subject"; return; }
    await "$subject" 5 "p['attention']['state'] == 'unknown'" || { bad "S8: attention is known before anyone publishes a focus: $(says "$subject")"; return; }
    local pid; pid="$(systemctl --user show -p MainPID --value wident-s8-idle.scope)"
    [ -n "$pid" ] && [ "$pid" != 0 ] || { bad "S8: the idle scope has no main process to name as focused"; return; }

    FIFO="/tmp/wident-s8-stdin-$$"
    mkfifo "$FIFO"
    python3 /tmp/wident-vm-workload-s8-publisher.py <"$FIFO" >/tmp/wident-vm-workload-s8-publisher.log 2>&1 &
    local publisher=$!
    CHILDREN+=("$publisher")
    # Opening the write end waits for the publisher to hold the read end,
    # and keeps it open, so that the publisher reads one change per line
    # and only ends when the write end is closed again.
    exec 3>"$FIFO"
    local owned=no
    local deadline=$((SECONDS + 10))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if busctl --user call org.freedesktop.DBus NameHasOwner io.kleinia.Desktop >/dev/null 2>&1; then
            owned=yes
            break
        fi
        sleep 0.2
    done
    if [ "$owned" = no ]; then
        bad "S8: the fake publisher did not own io.kleinia.Desktop within 10 s"
        exec 3>&-
        return
    fi

    # From nothing to focused: the publisher names the main process of the
    # idle scope as the focused window.
    printf '{"focus": {"app_id": "", "pid": %s, "title": "S8", "fullscreen": false}, "windows": [[%s, false]]}\n' "$pid" "$pid" >&3
    if await "$subject" 10 "p['attention']['state'] == 'focused'"; then
        ok "S8: the focus of the fake publisher makes the idle scope focused"
    else
        bad "S8: attention is $(says "$subject") while the fake publisher names its process as focused"
    fi

    # ...and away again: with a focus published and nothing focused, the
    # scope is in the background and no longer unknown.
    printf '{"focus": null, "windows": []}\n' >&3
    if await "$subject" 10 "p['attention']['state'] == 'background'"; then
        ok "S8: when the focus moves to nothing, the scope falls back to background"
    else
        bad "S8: attention is $(says "$subject") after the fake publisher dropped its focus"
    fi

    exec 3>&-
    # The publisher ends at the end of its input; one that does not is
    # killed, and the scenario says so.
    deadline=$((SECONDS + 5))
    while kill -0 "$publisher" >/dev/null 2>&1 && [ "$SECONDS" -lt "$deadline" ]; do
        sleep 0.2
    done
    if kill -0 "$publisher" >/dev/null 2>&1; then
        kill "$publisher" >/dev/null 2>&1
        bad "S8: the fake publisher did not exit at the end of its input"
    else
        ok "S8: the fake publisher exited with its input"
    fi
    systemctl --user stop wident-s8-idle.scope >/dev/null 2>&1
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
