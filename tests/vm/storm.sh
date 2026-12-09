#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# storm.sh <seconds> [workers] — a storm of process events, for overhead.sh
# stress to measure the daemon in. Run it in a scope of its own.
#
# A large build is a storm of process events: compilers that fork
# assemblers and linkers, hundreds of them a second, each a task that
# appears, runs and is gone. This is the same shape without a toolchain,
# which the image does not have: `workers` process starters (2 unless said)
# start one short-lived process after the other, for `seconds`.

set -u

seconds="${1:?storm.sh: how many seconds}"
workers="${2:-2}"

one()
{
    local end=$((SECONDS + seconds))
    while [ "$SECONDS" -lt "$end" ]; do
        /bin/true
    done
}

for _ in $(seq 1 "$workers"); do
    one &
done
wait
