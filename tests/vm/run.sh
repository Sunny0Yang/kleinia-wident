#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# run.sh — the end-to-end tests of a kleinia image, from the machine that
# runs the image.
#
#   tests/vm/run.sh [--keep] [--idle] [--interactive] [--stress] [S1 S3 ...]
#
# It puts the daemon, the tool, the unit, the bus policy and the rule packs
# of ./build-out/ into the guest, starts the daemon there, runs the
# scenarios inside the guest, and takes everything out again — unless
# --keep says to leave the daemon installed. The overhead measurements are
# not made unless asked for, since the first two take the guest ten to
# fifteen idle minutes each: --idle, --interactive and --stress each add
# one (tests/vm/overhead.sh says what they run).
#
# The guest is reached over SSH with a key:
#   WIDENT_VM_HOST    its address (required)
#   WIDENT_VM_USER    the logged-in user there (default: the name here)
#   WIDENT_VM_KEY     a private key that user accepts (default: ssh-agent)
#   WIDENT_VM_SUDO    the user's password for sudo, read from the
#                     environment and handed to sudo on its standard input
#   WIDENT_VM_KNOWN_HOSTS  a known_hosts file of this script's own, for a
#                     host whose own file knows the guest's address as that
#                     of another machine
# The image's /usr is read-only, so the files go to /var/usrlocal/bin,
# /etc and /run; nothing is layered into the image.

set -eu
# The password of a root() call travels on a pipe into ssh: without
# pipefail a failure of the remote command could hide behind the success
# of printf.
set -o pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
STAGE="$(mktemp -d /tmp/wident-vm-stage-XXXXXX)"
GUEST_DIR="/tmp/wident-vm-deploy"
KEEP=no
IDLE=no
INTERACTIVE=no
STRESS=no
SCENARIOS=()

cleanup()
{
    rm -rf "$STAGE"
}
trap cleanup EXIT

while [ $# -gt 0 ]; do
    case "$1" in
        --keep) KEEP=yes ;;
        --idle) IDLE=yes ;;
        --interactive) INTERACTIVE=yes ;;
        --stress) STRESS=yes ;;
        --) shift; SCENARIOS+=("$@"); break ;;
        -*) echo "run.sh: unknown option $1" >&2; exit 2 ;;
        *) SCENARIOS+=("$1") ;;
    esac
    shift
done

: "${WIDENT_VM_HOST:?run.sh: WIDENT_VM_HOST is the address of the guest}"
USER_GUEST="${WIDENT_VM_USER:-$(id -un)}"
SSH=(ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -o LogLevel=ERROR)
if [ -n "${WIDENT_VM_KEY:-}" ]; then
    SSH+=(-i "$WIDENT_VM_KEY" -o IdentitiesOnly=yes)
fi
SCP=(scp -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -o LogLevel=ERROR)
if [ -n "${WIDENT_VM_KEY:-}" ]; then
    SCP+=(-i "$WIDENT_VM_KEY" -o IdentitiesOnly=yes)
fi
if [ -n "${WIDENT_VM_KNOWN_HOSTS:-}" ]; then
    SSH+=(-o "UserKnownHostsFile=$WIDENT_VM_KNOWN_HOSTS")
    SCP+=(-o "UserKnownHostsFile=$WIDENT_VM_KNOWN_HOSTS")
fi
UID_GUEST=""

# guest <command...> — runs a command as the user.
guest()
{
    "${SSH[@]}" "$USER_GUEST@$WIDENT_VM_HOST" "$@"
}

# root <words...> — runs the words as one remote command line as root.
# sudo reads its password from its standard input, which is why the
# password travels on a pipe and not on a command line. A script this
# runs is staged below $GUEST_DIR first (like every file that goes into
# the guest): a script handed over the same pipe would have to share the
# standard input with the password, and only the first line of it would
# reach sudo while the rest was read by bash as the script.
root()
{
    printf '%s\n' "${WIDENT_VM_SUDO:-}" | "${SSH[@]}" "$USER_GUEST@$WIDENT_VM_HOST" "sudo -S -p '' $*"
}

# as_user <command...> — runs a command as the user in the desktop
# session's environment, from the directory the files were put in.
as_user()
{
    guest "cd $GUEST_DIR && XDG_RUNTIME_DIR=/run/user/$UID_GUEST WAYLAND_DISPLAY=wayland-0 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$UID_GUEST/bus $*"
}

echo "run.sh: building the staging directory"
mkdir -p "$STAGE/rules.d"
cp "$ROOT/build-out/widentd" "$ROOT/build-out/wident" "$STAGE/"
cp "$ROOT/dist/systemd/kleinia-widentd.service" "$ROOT/packaging/io.kleinia.Wident.conf" "$STAGE/"
cp "$ROOT"/rules.d/*.json "$STAGE/rules.d/"
cp "$ROOT/tests/vm/scenarios.sh" "$ROOT/tests/vm/overhead.sh" "$ROOT/tests/vm/storm.sh" \
    "$ROOT/tests/vm/login-logout.sh" "$STAGE/"
# The root scripts travel as files of the staging directory, so that
# root() can hand sudo a pipe with the password alone in it.
cat >"$STAGE/install-root.sh" <<'INSTALL'
set -eu
systemctl stop kleinia-widentd.service 2>/dev/null || true
install -d /var/usrlocal/bin /etc/kleinia/wident/rules.d
install -m 0755 /tmp/wident-vm-deploy/widentd /tmp/wident-vm-deploy/wident /var/usrlocal/bin/
# The unit names /usr/bin; on an image whose /usr is read-only the programs
# live in /var/usrlocal/bin, which /usr/local leads to.
sed 's|^ExecStart=/usr/bin/|ExecStart=/usr/local/bin/|' /tmp/wident-vm-deploy/kleinia-widentd.service >/etc/systemd/system/kleinia-widentd.service
install -m 0644 /tmp/wident-vm-deploy/io.kleinia.Wident.conf /etc/dbus-1/system.d/io.kleinia.Wident.conf
rm -f /etc/kleinia/wident/rules.d/*.json
install -m 0644 /tmp/wident-vm-deploy/rules.d/*.json /etc/kleinia/wident/rules.d/
systemctl daemon-reload
systemctl reload dbus.service
systemctl start kleinia-widentd.service
INSTALL
cat >"$STAGE/uninstall-root.sh" <<'UNINSTALL'
set -eu
systemctl stop kleinia-widentd.service 2>/dev/null || true
systemctl daemon-reload
rm -f /etc/systemd/system/kleinia-widentd.service /etc/dbus-1/system.d/io.kleinia.Wident.conf
rm -f /var/usrlocal/bin/widentd /var/usrlocal/bin/wident
rm -rf /etc/kleinia
systemctl reload dbus.service
UNINSTALL

echo "run.sh: putting it into the guest"
UID_GUEST="$(guest id -u)"
guest "rm -rf $GUEST_DIR && mkdir -p $GUEST_DIR"
"${SCP[@]}" -r "$STAGE/." "$USER_GUEST@$WIDENT_VM_HOST:$GUEST_DIR/"
root bash "$GUEST_DIR/install-root.sh"

echo "run.sh: comparing what the guest got with what was built"
for tool in widentd wident; do
    built="$(sha256sum "$ROOT/build-out/$tool" | awk '{print $1}')"
    installed="$(guest "sha256sum /var/usrlocal/bin/$tool" | awk '{print $1}')"
    if [ "$built" != "$installed" ]; then
        echo "run.sh: $tool in the guest does not match the build: $installed, wanted $built" >&2
        exit 1
    fi
done

echo "run.sh: the daemon's fence in the guest"
fence="$(root systemctl show kleinia-widentd.service -p MemoryMax -p MemorySwapMax)"
echo "$fence"
case "$fence" in
    *"MemoryMax=134217728"*) ;;
    *) echo "run.sh: the unit in the guest has no MemoryMax of 128 MiB" >&2; exit 1 ;;
esac
case "$fence" in
    *"MemorySwapMax=0"*) ;;
    *) echo "run.sh: the unit in the guest does not bar the daemon from swap" >&2; exit 1 ;;
esac

echo "run.sh: waiting for the daemon"
for _ in $(seq 1 60); do
    if guest "/usr/local/bin/wident show" >/dev/null 2>&1; then
        break
    fi
    sleep 0.5
done
guest "/usr/local/bin/wident show" >/dev/null || { echo "run.sh: the daemon did not come up" >&2; exit 1; }

status=0
echo "run.sh: the login and the logout of a user of its own"
set +e
root env WIDENT=/usr/local/bin/wident bash "$GUEST_DIR/login-logout.sh" 2>&1
[ $? -eq 0 ] || status=1
set -e

echo "run.sh: scenarios"
set +e
as_user "bash scenarios.sh ${SCENARIOS[*]:-}" 2>&1
[ $? -eq 0 ] || status=1
if [ "$IDLE" = yes ]; then
    echo "run.sh: overhead, ten idle minutes (the guest is left alone)"
    as_user "bash overhead.sh idle" 2>&1
    [ $? -eq 0 ] || status=1
fi
if [ "$INTERACTIVE" = yes ]; then
    echo "run.sh: overhead, fifteen minutes of the scenarios"
    as_user "bash overhead.sh interactive" 2>&1
    [ $? -eq 0 ] || status=1
fi
if [ "$STRESS" = yes ]; then
    echo "run.sh: overhead, three storms of processes"
    as_user "storms=0; for kind in fork exec-same exec-distinct; do bash overhead.sh stress \$kind || storms=1; done; exit \$storms" 2>&1
    [ $? -eq 0 ] || status=1
fi
set -e

if [ "$KEEP" = no ]; then
    echo "run.sh: taking it out of the guest"
    root bash "$GUEST_DIR/uninstall-root.sh"
    guest "rm -rf $GUEST_DIR"
fi

echo "run.sh: $([ "$status" -eq 0 ] && echo passed || echo FAILED)"
exit "$status"
