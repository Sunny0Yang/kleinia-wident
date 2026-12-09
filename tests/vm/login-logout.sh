#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# login-logout.sh — a user logs in and logs out: the subjects follow.
#
#   tests/vm/login-logout.sh
#
# Runs as root inside the image, against the installed daemon. It makes a
# user of its own, opens a login session for it, and wants the daemon to
# publish the units of the user's manager within 10 s. It ends the session
# and wants them gone within 30 s. The user is taken out again whatever
# comes out.
#
# The session is a transient service with PAMName=login: the login stack
# runs pam_systemd, which registers the session with logind, and logind
# starts the user's manager and runtime directory as for any login. The
# daemon follows logind, connects to the user's bus and watches the user's
# manager.
#
# The tool is $WIDENT, else wident.

set -u

WIDENT="${WIDENT:-wident}"
SERVICE="${SERVICE:-kleinia-widentd.service}"
GUEST=wident-guest
UNIT=wident-guest-session.service

PASS=0
FAIL=0

ok()   { echo "PASS: $*"; PASS=$((PASS + 1)); }
bad()  { echo "FAIL: $*"; FAIL=$((FAIL + 1)); }

cleanup()
{
    systemctl stop "$UNIT" >/dev/null 2>&1
    if getent passwd "$GUEST" >/dev/null; then
        uid="$(id -u "$GUEST")"
        # The user's manager stays a while after the last session ended, and
        # `userdel` refuses a user whose processes still run.
        systemctl stop "user@$uid.service" >/dev/null 2>&1
        deadline=$((SECONDS + 20))
        while pgrep -u "$uid" >/dev/null 2>&1 && [ "$SECONDS" -lt "$deadline" ]; do
            sleep 0.5
        done
        userdel -r "$GUEST" >/dev/null 2>&1
        rm -rf "/var/home/$GUEST"
    fi
}
trap cleanup EXIT

# subjects <uid> — the subjects the daemon publishes for a user, one a line.
subjects()
{
    "$WIDENT" show 2>/dev/null | awk -v prefix="user-$1/" 'index($1, prefix) == 1 {print $1}'
}

[ "$(id -u)" -eq 0 ] || { echo "login-logout: runs as root" >&2; exit 2; }
pid="$(systemctl show -p MainPID --value "$SERVICE")"
[ -n "$pid" ] && [ "$pid" != 0 ] || { echo "login-logout: $SERVICE is not running" >&2; exit 2; }
if getent passwd "$GUEST" >/dev/null; then
    echo "login-logout: $GUEST exists already" >&2
    exit 2
fi

useradd -m -s /sbin/nologin "$GUEST" || { echo "login-logout: $GUEST cannot be made" >&2; exit 2; }
uid="$(id -u "$GUEST")"
before="$(subjects "$uid")"
[ -z "$before" ] && ok "nothing is published for user $uid before the login" || bad "published before any login: $before"

if systemd-run --quiet --unit="$UNIT" -p PAMName=login -p "User=$GUEST" --uid="$GUEST" --collect sleep 300 >/dev/null 2>&1; then
    started=$SECONDS
    listed=""
    deadline=$((SECONDS + 10))
    while [ "$SECONDS" -lt "$deadline" ]; do
        listed="$(subjects "$uid")"
        [ -n "$listed" ] && break
        sleep 0.5
    done
    if [ -n "$listed" ]; then
        ok "the login has subjects published within $((SECONDS - started)) s: $(echo "$listed" | tr '\n' ' ')"
    else
        bad "no subject of user $uid was published within 10 s"
    fi

    systemctl stop "$UNIT"
    started=$SECONDS
    left="$listed"
    deadline=$((SECONDS + 30))
    while [ "$SECONDS" -lt "$deadline" ]; do
        left="$(subjects "$uid")"
        [ -z "$left" ] && break
        sleep 0.5
    done
    if [ -z "$left" ]; then
        ok "the logout takes them away within $((SECONDS - started)) s"
    else
        bad "still published 30 s after the logout: $left"
    fi
else
    bad "the login session cannot be opened"
fi

echo
echo "login-logout: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
