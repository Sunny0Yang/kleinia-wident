#!/usr/bin/env bash
# Eight processes each spinning on one core for 40 seconds, in a scope of
# their own and with nobody looking at it: work in the background that
# takes every core it can get.
#
# Prints the monotonic microseconds at which the work started and at which
# it ended, one to a line: START <us> and END <us>.
set -eu

now() { python3 -c 'import time; print(time.monotonic_ns() // 1000)'; }

started="$(now)"
systemd-run --user --scope --quiet --unit=wident-s5-cpu bash -c '
    for worker in 1 2 3 4 5 6 7 8; do
        python3 -c "
import time
until = time.monotonic() + 40
x = 1.0000001
while time.monotonic() < until:
    for _ in range(200000):
        x = x * 1.0000001 % 10.0
" &
    done
    wait'
ended="$(now)"

echo "START $started"
echo "END $ended"
