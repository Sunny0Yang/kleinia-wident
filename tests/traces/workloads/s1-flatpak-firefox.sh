#!/usr/bin/env bash
# Firefox as a Flatpak, opened on a window of its own and closed again
# twenty seconds later. The Flatpak session helper puts it in a scope
# named after the application and the pid of the process that started it.
#
# Prints the monotonic microseconds at which it was started and at which
# it was closed (START <us> and END <us>), and the scope it ran in, whose
# name carries the pid of the launcher: SUBJECT <scope>.
set -eu

flatpak info org.mozilla.firefox >/dev/null 2>&1 || { echo "Firefox is not installed as a Flatpak" >&2; exit 1; }
[ -n "${WAYLAND_DISPLAY:-}" ] || { echo "WAYLAND_DISPLAY is not set: no desktop session" >&2; exit 1; }

now() { python3 -c 'import time; print(time.monotonic_ns() // 1000)'; }

started="$(now)"
flatpak run org.mozilla.firefox --new-window about:blank >/dev/null 2>&1 &
launcher=$!
scope=""
for _ in $(seq 1 100); do
    scope="$(systemctl --user list-units --no-legend --plain 'app-flatpak-org.mozilla.firefox-*' 2>/dev/null | awk '{print $1}' | head -n 1)"
    [ -n "$scope" ] && break
    sleep 0.1
done
[ -n "$scope" ] || { echo "Firefox did not start" >&2; kill "$launcher" 2>/dev/null; exit 1; }
sleep 20
pkill -u "$(id -u)" -f 'org.mozilla.firefox' || true
kill "$launcher" 2>/dev/null || true
wait "$launcher" 2>/dev/null || true
ended="$(now)"

echo "START $started"
echo "END $ended"
echo "SUBJECT $scope"
