# SPDX-License-Identifier: Apache-2.0
# Copyright (c) 2026 The Kleinia Authors
#
# Unified build interface: just build / test / package.
# All build artifacts land in ./build-out/ (gitignored).

default: build

# Package version (tag-driven; short sha until the first tag exists)
version := `git describe --tags --always 2>/dev/null || echo 0.1.0`

# Syntax-compile the Python package and tests (pure-Python build semantics).
# PYTHONPYCACHEPREFIX redirects all bytecode into ./build-out/pycache so the
# source tree stays free of __pycache__.
build:
    mkdir -p build-out
    PYTHONPYCACHEPREFIX=./build-out/pycache python3 -m compileall -q wident tests

# Run the unittest suite (fixture-driven; the repo uses stdlib unittest only)
test: build
    PYTHONPYCACHEPREFIX=./build-out/pycache python3 -m unittest discover -s tests -v

# Package the wident package directory and CLI wrapper into an RPM
# (version is rendered from git into a transient root-level config)
package: build
    sed "s/{{"{{PKG_VERSION}}"}}/{{version}}/" dist/nfpm.yaml > .nfpm.rendered.yaml
    nfpm pkg -f .nfpm.rendered.yaml -p rpm -t build-out/
    rm -f .nfpm.rendered.yaml

# Build the OCI image (embeds the RPM via dist/Containerfile) into the local store
image:
    podman build -f dist/Containerfile -t localhost/kleinia/kleinia-wident:{{version}} .

clean:
    rm -rf build-out
