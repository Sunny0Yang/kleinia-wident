# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# Unified build interface: just build / test / package.
# All build artifacts land in ./build-out/ (gitignored).

default: build

# Package version (tag-driven; short sha until the first tag exists)
version := `git describe --tags --always 2>/dev/null || echo 0.1.0`

# Build the daemon and the command line tool into ./build-out/
build:
	CARGO_TARGET_DIR=./build-out/target cargo build --release
	mkdir -p build-out
	cp build-out/target/release/widentd build-out/target/release/wident build-out/

# Run the workspace test suite (unit, integration and replay tests; live
# tests are #[ignore]d and belong to `just test-live`), then the
# end-to-end test of the replay mode on a private bus
# (tests/e2e-replay.sh prints SKIPPED and exits 0 when no private bus is available),
# then every recorded trace against the profiles frozen for it, measured
# against its labels and the pass lines (tests/traces.sh --metrics)
test: build
	CARGO_TARGET_DIR=./build-out/target cargo test
	tests/e2e-replay.sh
	tests/traces.sh --metrics

# The live tests of wident-providers touch the real system, so they are
# run by hand and not with `just test`. Their whole output lands in
# build-out/test-live.log. A test that skips says "SKIP: <reason>" on its
# error stream; every skip must be one this environment expects, so that a
# test which quietly does nothing is never mistaken for one that passed.
test-live:
	#!/bin/sh
	set -eu
	mkdir -p build-out
	log=build-out/test-live.log
	status=0
	CARGO_TARGET_DIR=./build-out/target cargo test -p wident-providers -- --ignored --nocapture >"$log" 2>&1 || status=$?
	sed -n 's/^SKIP: //p' "$log" | sort -u >build-out/test-live.skips
	unexpected=0
	while IFS= read -r reason; do
		[ -n "$reason" ] || continue
		case "$reason" in
			"this test needs root") ;;
			"/usr/bin/rpm is not installed") ;;
			"needs root and WIDENT_TEST_PIPEWIRE_UID naming another user") ;;
			*) echo "test-live: a skip this environment does not expect: $reason"; unexpected=1 ;;
		esac
	done <build-out/test-live.skips
	grep -E '^test result:' "$log" || true
	exit "$((status > unexpected ? status : unexpected))"

# What the daemon costs on the machine the build was made on, from its own
# figures and the kernel's: the three storms of processes unless modes are
# named, several as one argument — `just test-overhead "idle interactive"`
# (tests/host-overhead.sh starts the daemon as the user, fenced, on a bus of
# its own, and takes it down again)
test-overhead modes="stress":
	tests/host-overhead.sh {{modes}}

# The gate for a change to the rule packs: the schema by an independent
# validator, the daemon's own loading, that a pack which must be refused
# is (tests/rules.sh needs `pip install check-jsonschema`), and that the
# recorded traces still amount to what is frozen for them, measured
# against the pass lines (tests/traces.sh --metrics)
lint-rules: build
	tests/rules.sh
	tests/traces.sh --metrics

# Package the daemon, the tool, the unit, the bus policy and the rule packs
# into an RPM. packaging/install-destdir.sh stages everything under
# ./build-out/stage/ (fresh each run); dist/nfpm.yaml packs the stage
# (version is rendered from git into a transient root-level config)
package: build
	rm -rf build-out/stage
	DESTDIR="$PWD/build-out/stage" ./packaging/install-destdir.sh
	sed "s/{{"{{PKG_VERSION}}"}}/{{version}}/" dist/nfpm.yaml > .nfpm.rendered.yaml
	nfpm pkg -f .nfpm.rendered.yaml -p rpm -t build-out/
	rm -f .nfpm.rendered.yaml

# Build the OCI image (embeds the RPM via dist/Containerfile) into the local store
image:
	podman build -f dist/Containerfile -t localhost/kleinia/kleinia-wident:{{version}} .

# Build the RPM-carrier OCI image (FROM scratch carrying /rpms/*.rpm) consumed
# by the kleinia assembly repo
artifact:
	podman build -f dist/Containerfile --target artifacts -t localhost/kleinia/kleinia-wident:rpm .

# Publish the artifact image ($KLN_REGISTRY contract, default ghcr.io/<owner>)
push:
	bash scripts/push.sh

clean:
	rm -rf build-out
