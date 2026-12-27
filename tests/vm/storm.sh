#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# storm.sh <seconds> [workers] [cap] [kind] — a storm of process events, for
# overhead.sh stress to measure the daemon in. Run it in a scope of its own.
#
# A large build is a storm of process events: compilers that fork
# assemblers and linkers, hundreds of them a second, each a task that
# appears, runs and is gone. This is the same shape without a toolchain,
# which the image does not have: `workers` process starters (2 unless
# said) start one short-lived process after the other, for at most
# `seconds`. What one start is depends on the kind of the storm:
#   fork           a fork and nothing else; the child ends at once. What a
#                  shell does for a subshell.
#   exec-same      /bin/true, over and over: the same command line every
#                  time. What a build does with its compilers.
#   exec-distinct  /bin/sh -c "exit N", over and over: a command line of
#                  its own every time. What a script does that runs another
#                  command for every file.
# The kind is exec-same unless said.
#
# Every process the storm starts counts against `cap` (2000 unless said),
# the starters included: a starter is a `timeout` and the shell it runs. A
# starter that used up its share stops, so a storm that runs away in numbers
# cannot happen. The starters are ended ten seconds after the storm's time
# at the latest, hard-killed two seconds after that.
#
# The storm leaves nothing behind: when it ends, the only widentd on the
# machine is the one SERVICE runs (kleinia-widentd.service unless said),
# asked for through SYSTEMCTL (systemctl unless said).

set -u

seconds="${1:?storm.sh: how many seconds}"
workers="${2:-2}"
cap="${3:-2000}"
kind="${4:-exec-same}"

case "$kind" in
    fork|exec-same|exec-distinct) ;;
    *) echo "storm.sh: '$kind' is not a kind of storm: fork, exec-same or exec-distinct" >&2; exit 2 ;;
esac
case "$seconds:$workers:$cap" in
    *[!0-9:]*) echo "storm.sh: seconds, workers and cap are numbers" >&2; exit 2 ;;
esac
[ "$workers" -ge 1 ] || { echo "storm.sh: there is at least one starter" >&2; exit 2; }

# Two processes per starter: the timeout and the shell it runs.
each=$(((cap - 2 * workers) / workers))
[ "$each" -ge 1 ] || { echo "storm.sh: a cap of $cap leaves nothing for $workers starters to start" >&2; exit 2; }

# start <n> — the nth process of the storm, from its start to its end.
start()
{
    case "$kind" in
        fork) ( : ) ;;
        exec-same) /bin/true ;;
        exec-distinct) /bin/sh -c "exit $1" ;;
    esac
}

# starter — one process after the other until the share is used up or the
# time is over.
starter()
{
    local end=$((SECONDS + storm_seconds)) started=0
    while [ "$SECONDS" -lt "$end" ] && [ "$started" -lt "$storm_each" ]; do
        start "$started"
        started=$((started + 1))
    done
    echo "storm: a starter started $started"
}

# The starters run as shells of their own, under timeout, and are given
# the function and the numbers they need.
export -f start starter
export storm_seconds="$seconds" storm_each="$each" kind="$kind"

for _ in $(seq 1 "$workers"); do
    timeout -k 2 "$((seconds + 10))" bash -c starter &
done
wait

# The only widentd allowed afterwards is the one the service runs.
service_pid="$(command ${SYSTEMCTL:-systemctl} show -p MainPID --value "${SERVICE:-kleinia-widentd.service}")"
stray=0
for found in $(pgrep -x widentd); do
    [ "$found" = "$service_pid" ] || { echo "storm: widentd $found is not the service's main process ($service_pid): the storm left a daemon behind" >&2; stray=1; }
done
exit "$stray"
