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
# tests are #[ignore]d, run them with
# `cargo test -p wident-providers -- --ignored --nocapture`), then the
# end-to-end test of the replay mode on a private bus
# (tests/e2e-replay.sh prints SKIPPED and exits 0 when no private bus is available),
# then every recorded trace against the profiles frozen for it, measured
# against its labels and the pass lines (tests/traces.sh --metrics)
test: build
	CARGO_TARGET_DIR=./build-out/target cargo test
	tests/e2e-replay.sh
	tests/traces.sh --metrics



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
