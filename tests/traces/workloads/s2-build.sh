#!/usr/bin/env bash
# A build in a terminal: `cargo build` of this workspace from cold, in a
# scope of its own. Compilers come and go and every core is busy.
#
# Prints the monotonic microseconds at which the build started and at which
# it ended, one to a line: START <us> and END <us>.
set -eu

root="$(cd "$(dirname "$0")/../../.." && pwd)"
target="$(mktemp -d /tmp/wident-s2-target-XXXXXX)"
trap 'rm -rf "$target"' EXIT

now() { python3 -c 'import time; print(time.monotonic_ns() // 1000)'; }

started="$(now)"
systemd-run --user --scope --quiet --unit=wident-s2-build \
    env CARGO_TARGET_DIR="$target" CARGO_TERM_COLOR=never \
    cargo build --workspace --locked --manifest-path "$root/Cargo.toml"
ended="$(now)"

echo "START $started"
echo "END $ended"
