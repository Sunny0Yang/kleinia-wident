#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
# Stage what `just package` packs under DESTDIR: the two programs, the
# systemd unit, the D-Bus bus policy and the rule packs with their schema.
#   DESTDIR=$PWD/build-out/stage ./packaging/install-destdir.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DESTDIR="${DESTDIR:-}"

die() { echo "install-destdir: ERROR: $*" >&2; exit 1; }

[ -n "$DESTDIR" ] || die "DESTDIR is empty; refusing to touch the live system (refusing an empty DESTDIR is intentional)."

# --- 1. programs (built by `just build`) ------------------------------------
for binary in widentd wident; do
    [ -x "$ROOT/build-out/$binary" ] || die "$ROOT/build-out/$binary is missing (run: just build)"
    install -D -m 0755 "$ROOT/build-out/$binary" "$DESTDIR/usr/bin/$binary"
done

# --- 2. systemd unit and D-Bus bus policy -----------------------------------
install -D -m 0644 "$ROOT/dist/systemd/kleinia-widentd.service" \
    "$DESTDIR/usr/lib/systemd/system/kleinia-widentd.service"
install -D -m 0644 "$ROOT/packaging/io.kleinia.Wident.conf" \
    "$DESTDIR/usr/share/dbus-1/system.d/io.kleinia.Wident.conf"

# --- 3. rule packs: data, so every pack validates before it ships ----------
mkdir -p "$DESTDIR/usr/lib/kleinia/wident/rules.d/schema"
for pack in "$ROOT"/rules.d/*.json; do
    install -m 0644 "$pack" "$DESTDIR/usr/lib/kleinia/wident/rules.d/$(basename "$pack")"
done
install -m 0644 "$ROOT/rules.d/schema/rulepack.schema.json" \
    "$DESTDIR/usr/lib/kleinia/wident/rules.d/schema/rulepack.schema.json"

# --- 4. the administrator's rules directory (empty, created on install) ----
mkdir -p "$DESTDIR/etc/kleinia/wident/rules.d"

echo "install-destdir: staged under $DESTDIR"
