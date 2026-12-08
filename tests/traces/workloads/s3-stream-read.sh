#!/usr/bin/env bash
# A sequential read of a large file for a minute, in a scope of its own:
# a backup, a copy, a checksum of something big.
#
# Prints the monotonic microseconds at which the reading started and at
# which it ended, one to a line: START <us> and END <us>.
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
file="$(find /usr /opt /var/lib/flatpak -xdev -type f -size +80M 2>/dev/null | head -n 1)"
[ -n "$file" ] || { echo "no file of 80 MiB or more to read" >&2; exit 1; }

now() { python3 -c 'import time; print(time.monotonic_ns() // 1000)'; }

started="$(now)"
systemd-run --user --scope --quiet --unit=wident-s3-stream python3 "$here/read-direct.py" "$file" sequential 60
ended="$(now)"

echo "START $started"
echo "END $ended"
